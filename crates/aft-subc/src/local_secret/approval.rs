//! Per-operation approval. Only the final, checked delivery closure sees material.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(test)]
use serde_json::json;
use serde_json::Value;
use zeroize::Zeroizing;

use super::cards::{self, AuthorizationStamp, CardDb, PendingCard, Withdrawal};
use super::open_card::OpenCard;
use super::refusal::{NothingGiven, Program, Refusal};
use super::rules::{self, GitOperation, RuleDuration, RuleKey};
use super::sealed_text::SealedText;
use super::statement::{
    self, Answer, Command, Grant, ProxyTarget, Request, SshTarget, SudoDetails, SudoTarget,
    Undoable,
};
use crate::secret::consent::{card_end_ms, CardHold};
use crate::secret::vault::{Material, SecretUseTransport};
use crate::secret::vault_card::{Step, VaultCardWait, VaultFault, ASK_INTERVAL};
use crate::secret::wire::ApprovalRequest;
use crate::secret::{SecretConsentRequest, SecretScope};

use aft_net::local_secret::approval_wait::ApprovalWait;
use aft_net::local_secret::authorization::Authorization;
use aft_net::local_secret::card_log::{CardEnd, CardLog};
use aft_net::local_secret::custody::{
    validate_sudo_password, ApprovalFuture, Approved, Credential, PendingConsent, Result,
};
use aft_net::local_secret::operations::{
    Consent, Context, CredentialHelper, GitRequest, SshKey, SshPassphraseRequest, SshSignRequest,
    SshSigner, SudoRequest,
};

mod card_text;
mod program_input_recovery;
mod sudo_grants;
use card_text::encode_card;
use program_input_recovery::CancelProgramStart;
use sudo_grants::{SudoGrants, SudoLease};

/// How long AFT's own cards stay open, and a vault's card without a named end.
const CARD_OPEN_MS: i64 = 600_000;
/// How long a password or an approval for sudo is usable after the person's yes.
const SUDO_VALUE_LIFETIME_MS: i64 = 600_000;

/// The vault's answer to one ask, or the refusal it stands for and why.
enum VaultReply {
    Answer(Answer),
    Failed(Refusal<'static>, VaultFault),
}

/// A card that this broker filed.
#[derive(Clone)]
struct HeldCard {
    pending: PendingCard,
    /// Set if the card shows the vault's statement.
    vault: Option<VaultCard>,
    recorded: bool,
    sudo_queue: Option<aft_net::local_secret::approval_wait::ApprovalWaits>,
}

/// What a card with the vault's statement needs beyond AFT's own cards. It stays
/// open when its command ends, and the same command run again gets it back: the
/// vault goes on giving the same request until the request's end, and the
/// approval service then returns the card it has. A card that AFT had withdrawn
/// would refuse the command until then.
#[derive(Clone)]
struct VaultCard {
    authorization: Arc<Authorization>,
    stamp: subc_protocol::scope::ScopeStamp,
    _hold: Option<Arc<CardHold>>,
}

impl std::ops::Deref for HeldCard {
    type Target = PendingCard;

    fn deref(&self) -> &PendingCard {
        &self.pending
    }
}

impl HeldCard {
    /// End the card with its command, unless a later command can use its answer.
    async fn withdraw(&self, consent: &dyn Consent) -> Withdrawal {
        match &self.vault {
            Some(vault) if !self.recorded && vault.authorization.is_current(&vault.stamp) => {
                Withdrawal::Replied
            }
            _ => consent.withdraw(&self.pending).await,
        }
    }
}

/// The vault's request behind a card.
struct VaultRequest {
    consent: SecretConsentRequest,
    expires_at_ms: i64,
    single_start: bool,
}

struct PendingCleanup {
    card: Option<HeldCard>,
    consent: Arc<dyn Consent>,
    db: CardDb,
}

// Drop the open card (and its key) before scheduling network cleanup if the
// receiver vanishes after the filing task has recorded the returned id.
struct FiledCard {
    open: OpenCard,
    log: CardLog,
    cleanup: PendingCleanup,
    waiting: Option<ApprovalWait>,
}

impl Drop for PendingCleanup {
    fn drop(&mut self) {
        let Some(card) = self.card.take() else {
            return;
        };
        let consent = self.consent.clone();
        let db = self.db.clone();
        // Cancellation must retract an approved but undelivered operation too.
        // If the runtime has ended, startup recovery still owns the durable row.
        spawn_detached(&*self.consent, async move {
            let settled = loop {
                if card.withdraw(&*consent).await == Withdrawal::Replied {
                    break true;
                }
                if card.sudo_queue.is_none() {
                    break false;
                }
                if now_ms() >= card.expires_at_ms {
                    break true;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            };
            if settled {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = db
                        .lock()
                        .map(|conn| cards::settle(&conn, &card.elicitation_id));
                })
                .await;
            }
        });
    }
}

/// Start work that a caller's cancellation must not stop. An ssh or git
/// command's runtime ends with the command and would take the work with it, so
/// it goes to the daemon's own runtime. That one also carries every frame to
/// and from the daemon: database work inside belongs on a blocking thread.
fn spawn_detached(consent: &dyn Consent, work: impl Future<Output = ()> + Send + 'static) {
    let runtime = consent
        .runtime()
        .or_else(|| tokio::runtime::Handle::try_current().ok());
    if let Some(runtime) = runtime {
        runtime.spawn(work);
    }
}

struct DeliveryCard {
    card: HeldCard,
    consent: Arc<dyn Consent>,
    db: CardDb,
}

impl PendingConsent for DeliveryCard {
    fn settle(&self) -> Result<()> {
        let conn = self.db.lock().map_err(|_| unavailable())?;
        cards::settle(&conn, &self.card.elicitation_id).map_err(|_| unavailable())
    }

    fn withdraw(self: Box<Self>) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move {
            if self.card.withdraw(&*self.consent).await == Withdrawal::Replied {
                let _ = self.settle();
            }
        })
    }

    fn cancel_on_drop(self: Box<Self>) {
        drop(PendingCleanup {
            card: Some(self.card),
            consent: self.consent,
            db: self.db,
        });
    }
}

pub struct Broker {
    context: Context,
    db: CardDb,
    authorization: Arc<Authorization>,
    consent: Arc<dyn Consent>,
    vault: Arc<dyn SecretUseTransport>,
    signer: Arc<dyn SshSigner>,
    helper: Arc<dyn CredentialHelper>,
    lost: tokio::sync::watch::Receiver<bool>,
    sudo_grants: Arc<SudoGrants>,
}

impl Broker {
    pub fn new(
        context: Context,
        db: CardDb,
        authorization: Arc<Authorization>,
        consent: Arc<dyn Consent>,
        vault: Arc<dyn SecretUseTransport>,
        signer: Arc<dyn SshSigner>,
        helper: Arc<dyn CredentialHelper>,
        lost: tokio::sync::watch::Receiver<bool>,
    ) -> Self {
        Self {
            context,
            db,
            authorization,
            consent,
            vault,
            signer,
            helper,
            lost,
            sudo_grants: SudoGrants::shared(),
        }
    }

    fn check(&self, program: Program) -> Result<()> {
        if !self.authorization.is_current(&self.context.stamp) {
            return Err(nothing(program, NothingGiven::AskerEnded));
        }
        if *self.lost.borrow() {
            return Err(Refusal::SecretCardLost);
        }
        Ok(())
    }

    /// [`Self::check`] once the person has said yes: no card can close any more
    /// before its answer.
    fn check_approved(&self, program: Program) -> Result<()> {
        self.check(program).map_err(|error| match error {
            Refusal::SecretCardLost => nothing(program, NothingGiven::RouteLost),
            error => error,
        })
    }

    async fn approved<T>(
        &self,
        value: T,
        program: Program,
        card: Option<HeldCard>,
        log: CardLog,
    ) -> Result<Approved<T>> {
        if let Err(error) = self.check_approved(program) {
            drop(value);
            let error = log.refuse(error);
            let _ = self.check_card(program, card.as_ref(), &log).await;
            return Err(error);
        }
        // A card with the vault's statement can stay open for a day, but what it
        // releases for sudo never lives longer than ten minutes.
        let expiry = (program == Program::Sudo).then(|| {
            let latest = now_ms() + SUDO_VALUE_LIFETIME_MS;
            card.as_ref()
                .map_or(latest, |card| card.expires_at_ms.min(latest))
        });
        let mut approved = Approved::new(
            value,
            expiry,
            self.context.stamp.clone(),
            self.authorization.clone(),
            program,
            card.map(|card| {
                Box::new(DeliveryCard {
                    card,
                    consent: self.consent.clone(),
                    db: self.db.clone(),
                }) as Box<dyn PendingConsent>
            }),
            self.lost.clone(),
            now_ms,
        );
        approved.set_card_log(log);
        Ok(approved)
    }

    /// Check an approved operation, and withdraw its card if it has to end.
    async fn check_card(
        &self,
        program: Program,
        card: Option<&HeldCard>,
        log: &CardLog,
    ) -> Result<()> {
        if let Err(error) = self.check_approved(program) {
            let error = log.refuse(error);
            if let Some(card) = card {
                if card.withdraw(&*self.consent).await == Withdrawal::Replied {
                    let _ = self.settle(program, card);
                }
            }
            return Err(error);
        }
        Ok(())
    }

    fn command(&self) -> Command<'_> {
        Command {
            argv: &self.context.argv,
            workdir: &self.context.workdir,
        }
    }

    pub(crate) async fn program_input(
        &self,
        wire: Request,
    ) -> aft_engine::local_secret::approval::ProgramInputApproval {
        use aft_net::local_secret::refusal::program_input::Reason;
        let program = Program::Door;
        let refusal = |error| match error {
            Refusal::SecretDeclined { .. } => Reason::Declined,
            Refusal::SecretApprovalExpired { .. } => Reason::Expired,
            Refusal::SecretCardLost
            | Refusal::NothingGiven {
                reason: NothingGiven::WaitInterrupted,
                ..
            } => Reason::Interrupted,
            other => Reason::Other(other),
        };
        aft_net::secret_proxy::protect_secret_process()
            .map_err(|_| Reason::Other(unavailable()))?;
        let mut held = None;
        let mut log = CardLog::default();
        let mut cleanup = PendingCleanup {
            card: None,
            consent: self.consent.clone(),
            db: self.db.clone(),
        };
        self.consent.ready().await.map_err(refusal)?;
        self.check(program).map_err(refusal)?;
        let mut cancel = CancelProgramStart::record(self, &wire).map_err(refusal)?;
        for _ in 0..2 {
            let answer = match self
                .ask_vault(&wire, program, held.is_some(), None, Some(&mut cancel))
                .await
            {
                Ok(answer) => answer,
                Err(error) => {
                    cancel.refused(&error);
                    return Err(refusal(error));
                }
            };
            match answer {
                Answer::Granted(Grant::ProgramInput(value)) => {
                    cancel.finished();
                    let approved = self
                        .approved(value, program, held, log)
                        .await
                        .map_err(refusal)?;
                    cleanup.card.take();
                    return Ok(approved);
                }
                Answer::ProgramInputRefused(reason) => {
                    if !cancel.saw_card
                        || matches!(
                            reason,
                            Reason::Declined
                                | Reason::Expired
                                | Reason::NotListed
                                | Reason::Changed
                                | Reason::Refused(_)
                                | Reason::Unusable
                                | Reason::StartUsed
                                | Reason::NoAppCanShow
                                | Reason::NoPassword
                                | Reason::ComputerRemoved
                                | Reason::Other(Refusal::SecretVaultFeatureOff { .. })
                                | Reason::Other(Refusal::NothingGiven {
                                    reason: NothingGiven::VaultRefusedUnasked,
                                    ..
                                })
                        )
                    {
                        cancel.finished();
                    }
                    return Err(reason);
                }
                Answer::ApprovalRequired(approval) if held.is_none() => {
                    cancel.card(Some(approval.expires_at_ms)).map_err(refusal)?;
                    let params = vault_card(&self.context, &approval);
                    let mut vault =
                        vault_request(&self.context, &approval, program).map_err(refusal)?;
                    vault.single_start = true;
                    let result = self
                        .card(params, None, program, None, Some(vault), None)
                        .await;
                    let (_, card, asked) = match result {
                        Ok(approved) => approved,
                        Err(error) => {
                            cancel.refused(&error);
                            return Err(refusal(error));
                        }
                    };
                    cleanup.card = Some(card.clone());
                    held = Some(card);
                    log = asked;
                }
                _ => break,
            }
        }
        Err(Reason::Other(nothing(program, NothingGiven::VaultRefused)))
    }

    pub async fn sudo(&self, request: SudoRequest) -> Result<Approved<Material>> {
        validate_card_text(&self.context, Card::Sudo(&request))?;
        aft_net::secret_proxy::protect_secret_process()
            .map_err(|_| nothing(Program::Sudo, NothingGiven::SudoNotStarted))?;
        let wire = Request::sudo_password(
            &self.context.stamp,
            self.command(),
            SudoTarget {
                user: request.target_user.clone(),
            },
            SudoDetails {
                purpose: &self.context.purpose,
                expects: &request.expects,
                undoable: request.undoable,
            },
        )?;
        self.check(Program::Sudo)?;
        // The vault does not distinguish an identical command from the first
        // one. Hold its slot until the vault answers the first prompt or the
        // approval is dropped, so another command cannot use it first.
        let lease = {
            let acquire = self.sudo_grants.acquire(&wire);
            tokio::pin!(acquire);
            let deadline = tokio::time::Instant::now() + Duration::from_millis(CARD_OPEN_MS as u64);
            loop {
                tokio::select! {
                    lease = &mut acquire => break lease,
                    () = tokio::time::sleep(Duration::from_millis(25)) => {
                        self.check(Program::Sudo)?;
                        if tokio::time::Instant::now() >= deadline {
                            return Err(nothing(Program::Sudo, NothingGiven::SudoNotStarted));
                        }
                    }
                }
            }
        };
        let answer = self
            .ask_vault(&wire, Program::Sudo, false, Some(&lease), None)
            .await?;
        let (value, card, log) = match answer {
            Answer::Granted(Grant::SudoPassword(value)) => {
                // The vault has already released this grant. Keep the password
                // for the prompt in a buffer that is wiped when dropped.
                validate_sudo_password(&value)
                    .map_err(|_| nothing(Program::Sudo, NothingGiven::SudoPasswordUnusable))?;
                (value, None, CardLog::default())
            }
            Answer::ApprovalRequired(approval) => {
                let params = vault_card(&self.context, &approval);
                let vault = vault_request(&self.context, &approval, Program::Sudo)?;
                let (_, card, log) = self
                    .card(params, None, Program::Sudo, None, Some(vault), Some(&lease))
                    .await?;
                let mut approved = self
                    .approved(Material::new(Vec::new()), Program::Sudo, Some(card), log)
                    .await?;
                let vault = self.vault.clone();
                approved.defer(move || {
                    Box::pin(async move {
                        tokio::task::spawn_blocking(move || {
                            match vault_reply(&*vault, &wire, true) {
                                VaultReply::Answer(Answer::Granted(Grant::SudoPassword(value))) => {
                                    lease.clear();
                                    validate_sudo_password(&value).map_err(|_| {
                                        nothing(Program::Sudo, NothingGiven::SudoPasswordUnusable)
                                    })?;
                                    Ok(value)
                                }
                                VaultReply::Failed(refusal, _) => Err(refusal),
                                VaultReply::Answer(_) => {
                                    Err(nothing(Program::Sudo, NothingGiven::VaultRefused))
                                }
                            }
                        })
                        .await
                        .map_err(|_| nothing(Program::Sudo, NothingGiven::VaultSilent))?
                    })
                });
                return Ok(approved);
            }
            Answer::NotFound => {
                let label = card_text::sudo_label(&request.invoking_user, &request.computer);
                let key = SealedText::new("password", &label.english, 1022).map_err(codec_error)?;
                let params = encode_card(&self.context, Card::Sudo(&request), Some(&key))?;
                let (value, card, log) = self
                    .card(params, Some(key), Program::Sudo, None, None, None)
                    .await?;
                let value = value.ok_or(Refusal::SecretNotDelivered)?;
                validate_sudo_password(&value)
                    .map_err(|error| log.refused(CardEnd::TypedTextUnusable, error))?;
                (value, Some(card), log)
            }
            Answer::Ambiguous => {
                return Err(nothing(Program::Sudo, NothingGiven::VaultHasSeveral));
            }
            _ => return Err(nothing(Program::Sudo, NothingGiven::VaultUnreadable)),
        };
        self.approved(value, Program::Sudo, card, log).await
    }

    pub async fn ssh_sign(&self, request: SshSignRequest) -> Result<Approved<Material>> {
        validate_card_text(&self.context, Card::Ssh(&request.target))?;
        // Validate metadata even when a rule skips the card.
        let _ = statement::quote_argv(&self.context.argv)?;
        let (signature, card, log, rule) = match &request.source {
            SshKey::Agent => {
                let rule = RuleKey::Ssh {
                    user: request.target.user.clone(),
                    host: request.target.host.clone(),
                    port: request.target.port,
                    public_key: request.public_key.clone(),
                };
                let (card, log, rule) = self
                    .source_a(
                        encode_card(&self.context, Card::Ssh(&request.target), None)?,
                        rule,
                        Program::Ssh,
                    )
                    .await?;
                let mut cleanup = PendingCleanup {
                    card: card.clone(),
                    consent: self.consent.clone(),
                    db: self.db.clone(),
                };
                self.check_card(Program::Ssh, card.as_ref(), &log).await?;
                let signature = self
                    .signer
                    .agent_sign(&request.public_key, &request.data)
                    .await
                    .map_err(|_| {
                        log.refuse(nothing(Program::Ssh, NothingGiven::AgentGaveNothing))
                    })?;
                cleanup.card.take();
                (signature, card, log, rule)
            }
            SshKey::Vault { credential_id } => {
                let wire = Request::ssh_sign(
                    &self.context.stamp,
                    self.command(),
                    request.target.clone(),
                    credential_id,
                    &request.data,
                )?;
                match self.vault_operation(wire, Program::Ssh, None).await? {
                    Some((Grant::Ssh { signature, .. }, card, log)) => (signature, card, log, None),
                    _ => return Err(nothing(Program::Ssh, NothingGiven::VaultHasNone)),
                }
            }
            SshKey::EncryptedFile { path } => {
                let passphrase = self
                    .ssh_passphrase(SshPassphraseRequest {
                        file: path.clone(),
                        target: request.target.clone(),
                    })
                    .await?;
                // ssh gets a signature, not the passphrase, so the card's log entry
                // stays open until that signature is sent.
                let log = passphrase.card_log();
                let passphrase = passphrase.deliver(|value| value).await?;
                self.check_card(Program::Ssh, None, &log).await?;
                let signature = self
                    .signer
                    .file_sign(path, &request.public_key, &request.data, passphrase)
                    .await
                    .map_err(|error| log.refuse(error))?;
                (signature, None, log, None)
            }
        };
        let mut approved = self.approved(signature, Program::Ssh, card, log).await?;
        approved.set_rule(rule);
        Ok(approved)
    }

    pub async fn ssh_passphrase(
        &self,
        request: SshPassphraseRequest,
    ) -> Result<Approved<Material>> {
        validate_card_text(&self.context, Card::Passphrase(&request))?;
        let label = card_text::passphrase_label(&request.file);
        let key = SealedText::new("passphrase", &label.english, 4096).map_err(codec_error)?;
        let params = encode_card(&self.context, Card::Passphrase(&request), Some(&key))?;
        let (value, card, log) = self
            .card(params, Some(key), Program::Ssh, None, None, None)
            .await?;
        self.approved(
            value.ok_or(Refusal::SecretNotDelivered)?,
            Program::Ssh,
            Some(card),
            log,
        )
        .await
    }

    /// None means that nothing was asked for: the original 401 must reach git
    /// with no AFT refusal line.
    pub async fn git(&self, request: GitRequest) -> Result<Option<Approved<Credential>>> {
        use aft_net::local_secret::operations::GitCredentialSource;
        validate_card_text(&self.context, Card::Git(&request))?;
        let wire = Request::proxy(
            &self.context.stamp,
            ProxyTarget {
                host: request.target.host.clone(),
                path: request.request_path.clone(),
            },
        )?;
        let mut without_vault = request
            .source_unavailable
            .then_some(Refusal::GitSourceUnavailable);
        if request.only_source != Some(GitCredentialSource::Vault) && self.helper.configured() {
            let rule = RuleKey::Git {
                host: request.target.host.clone(),
                path: request.target.path.clone(),
                operation: request.operation,
            };
            let (card, log, rule) = self
                .source_a(
                    encode_card(&self.context, Card::Git(&request), None)?,
                    rule,
                    Program::Git,
                )
                .await?;
            let mut cleanup = PendingCleanup {
                card: card.clone(),
                consent: self.consent.clone(),
                db: self.db.clone(),
            };
            self.check_card(Program::Git, card.as_ref(), &log).await?;
            if let Ok(Some(value)) = self
                .helper
                .fill(&request.target, &request.credential_path)
                .await
            {
                cleanup.card.take();
                let mut approved = self.approved(value, Program::Git, card, log).await?;
                approved.set_rule(rule);
                approved.set_git_source(GitCredentialSource::Helper);
                return Ok(Some(approved));
            }
            // The vault can still have the credential, but it asks with its own card.
            log.ended(CardEnd::SourceFailed);
            if let Some(card) = card {
                self.settle(Program::Git, &card)?;
            }
            cleanup.card.take();
            without_vault = Some(nothing(Program::Git, NothingGiven::HelperHasNoLogin));
        }
        if request.only_source == Some(GitCredentialSource::Helper) {
            return Err(without_vault
                .unwrap_or_else(|| nothing(Program::Git, NothingGiven::HelperHasNoLogin)));
        }
        match self
            .vault_operation(wire, Program::Git, without_vault)
            .await?
        {
            Some((Grant::Proxy(value), card, log)) => {
                let (location, password) = value.into_parts();
                let user = statement::authorization_basic_user(&location)
                    .map_err(|_| log.refuse(nothing(Program::Git, NothingGiven::VaultRefused)))?;
                let mut approved = self
                    .approved(
                        Credential {
                            username: Zeroizing::new(user.as_bytes().to_vec()),
                            password,
                        },
                        Program::Git,
                        card,
                        log,
                    )
                    .await?;
                approved.set_git_source(GitCredentialSource::Vault);
                Ok(Some(approved))
            }
            None => Ok(None),
            _ => Err(nothing(Program::Git, NothingGiven::VaultUnreadable)),
        }
    }

    async fn source_a(
        &self,
        params: Value,
        rule: RuleKey,
        program: Program,
    ) -> Result<(Option<HeldCard>, CardLog, Option<rules::RuleLease>)> {
        self.check(program)?;
        let lookup = || {
            rules::lease(
                &**self.db.lock().map_err(|_| unavailable())?,
                &AuthorizationStamp::from(&self.context.stamp),
                &rule,
                now_ms(),
                |_| self.authorization.is_current(&self.context.stamp),
            )
            .map_err(|_| unavailable())
        };
        if let Some(rule) = lookup()? {
            return Ok((None, CardLog::default(), Some(rule)));
        }
        let (_, card, log) = self
            .card(params, None, program, Some(rule.clone()), None, None)
            .await?;
        let rule =
            lookup().map_err(|_| log.refuse(nothing(program, NothingGiven::ApprovalNotSaved)))?;
        Ok((Some(card), log, rule))
    }

    /// `without_vault` is why the person's own source gave nothing. It's what
    /// the command reads when the vault has nothing either or can't be reached.
    async fn vault_operation(
        &self,
        wire: Request,
        program: Program,
        without_vault: Option<Refusal<'static>>,
    ) -> Result<Option<(Grant, Option<HeldCard>, CardLog)>> {
        let mut approved = None;
        let mut log = CardLog::default();
        let mut cleanup = PendingCleanup {
            card: None,
            consent: self.consent.clone(),
            db: self.db.clone(),
        };
        for _ in 0..2 {
            if approved.is_some() {
                self.check_card(program, approved.as_ref(), &log).await?;
            } else {
                self.check(program)?;
            }
            let answer = match self
                .ask_vault(&wire, program, approved.is_some(), None, None)
                .await
            {
                Ok(answer) => answer,
                Err(error) if approved.is_some() => {
                    // An ended command is the reason, whatever the vault said.
                    self.check_card(program, approved.as_ref(), &log).await?;
                    return Err(log.refuse(error));
                }
                Err(Refusal::SecretApprovalUnavailable) => {
                    return Err(without_vault.unwrap_or(unavailable()));
                }
                Err(error) => return Err(error),
            };
            match answer {
                Answer::Granted(grant) => {
                    cleanup.card.take();
                    return Ok(Some((grant, approved, log)));
                }
                Answer::NotFound if approved.is_none() => {
                    return without_vault.map_or(Ok(None), Err);
                }
                Answer::Ambiguous if approved.is_none() => {
                    return Err(nothing(program, NothingGiven::VaultHasSeveral));
                }
                Answer::ApprovalRequired(approval) if approved.is_none() => {
                    let params = vault_card(&self.context, &approval);
                    let vault = vault_request(&self.context, &approval, program)?;
                    let (_, card, asked) = self
                        .card(params, None, program, None, Some(vault), None)
                        .await?;
                    approved = Some(card);
                    log = asked;
                    cleanup.card = approved.clone();
                }
                _ => return Err(log.refuse(nothing(program, NothingGiven::VaultRefused))),
            }
        }
        Err(log.refuse(nothing(program, NothingGiven::VaultRefused)))
    }

    async fn ask_vault_once(
        &self,
        wire: &Request,
        program: Program,
        approved: bool,
    ) -> Result<VaultReply> {
        let vault = self.vault.clone();
        let request = wire.clone();
        let authorization = self.authorization.clone();
        let stamp = self.context.stamp.clone();
        let reply = tokio::task::spawn_blocking(move || {
            if !authorization.is_current(&stamp) {
                return Err(nothing(program, NothingGiven::AskerEnded));
            }
            Ok(vault_reply(&*vault, &request, approved))
        })
        .await
        .map_err(|_| unavailable())??;
        // An answer that arrives after the authorization ended is dropped here.
        self.check(program)?;
        Ok(reply)
    }

    /// Ask the vault, and repeat the same request while a card that the vault
    /// filed itself is open. Program-input starts can be cancelled by start ID
    /// even when the vault, rather than AFT, filed the card.
    /// `approved` says that the person already said yes to a card of AFT.
    async fn ask_vault(
        &self,
        wire: &Request,
        program: Program,
        approved: bool,
        sudo_lease: Option<&SudoLease>,
        mut cancel: Option<&mut CancelProgramStart<'_>>,
    ) -> Result<Answer> {
        if cancel.is_none() {
            // Program input already waited before recording its start.
            self.consent.ready().await?;
        }
        let mut open_ms = CARD_OPEN_MS;
        let mut wait = VaultCardWait::default();
        let mut deadline = None;
        // The observation stays live between polls for the vault's card.
        let mut approval_wait = None;
        let mut card_id = None;
        let mut unused = sudo_lease.filter(|lease| lease.is_marked());
        loop {
            let mut reply = self.ask_vault_once(wire, program, approved).await.map_err(
                |error| match deadline {
                    Some(_) => open_without_aft(error, program),
                    None => error,
                },
            )?;
            let mut repeated = false;
            if let Some(lease) = unused {
                match reply {
                    VaultReply::Answer(Answer::Granted(Grant::SudoPassword(_))) => {
                        // This release is for an earlier start. Wipe it before
                        // asking for a new approval, and never retry a release twice.
                        drop(reply);
                        lease.clear();
                        unused = None;
                        repeated = true;
                        reply = self.ask_vault_once(wire, program, approved).await?;
                        if matches!(reply, VaultReply::Answer(Answer::Granted(_))) {
                            drop(reply);
                            return Err(nothing(program, NothingGiven::VaultRefused));
                        }
                    }
                    VaultReply::Answer(Answer::ApprovalRequired(_) | Answer::CardFiled(_)) => {
                        lease.clear();
                        unused = None;
                    }
                    _ => {}
                }
            }
            let step = match &reply {
                VaultReply::Answer(Answer::CardFiled(card)) => {
                    if let Some(cancel) = &mut cancel {
                        cancel.card(card.expires_at_ms)?;
                    }
                    let now = now_ms();
                    let step = wait.card(card, now.max(0) as u64);
                    let previous_end = deadline;
                    if deadline.is_none()
                        || (card.request_id.is_some() && card.request_id != card_id)
                    {
                        card_id.clone_from(&card.request_id);
                        let named = card_id
                            .as_ref()
                            .map_or(String::new(), |id| format!(" request_id={id:?}"));
                        crate::slog_info!(
                            "local secret card filed by the vault: program={program:?}{named}"
                        );
                        // A card that replaces an expired one says nothing about
                        // it, and one without an end gets no more time than the
                        // first one.
                        if step == Step::AskAgain
                            && (card.expires_at_ms.is_some() || deadline.is_none())
                        {
                            let end = card_end(card.expires_at_ms, now);
                            open_ms = end - now;
                            deadline = Some(end);
                        }
                    }
                    if step == Step::AskAgain
                        && (deadline != previous_end || approval_wait.is_none())
                    {
                        approval_wait = deadline
                            .zip(self.context.approval_waits.as_ref())
                            .map(|(end, waits)| waits.filed(program, end));
                    }
                    step
                }
                VaultReply::Answer(_) => Step::GiveUp,
                VaultReply::Failed(..) if repeated => Step::GiveUp,
                VaultReply::Failed(_, fault) => wait.fault(fault),
            };
            if !wait.waiting() {
                approval_wait = None;
            }
            match step {
                Step::AskAgain => {}
                Step::Declined | Step::Expired => {
                    if !matches!(reply, VaultReply::Answer(Answer::CardFiled(_))) {
                        if let Some(cancel) = &mut cancel {
                            cancel.finished();
                        }
                    }
                    return Err(match step {
                        Step::Declined => declined(program),
                        _ => expired(program, open_ms),
                    });
                }
                Step::GiveUp => {
                    return match reply {
                        VaultReply::Answer(answer) => Ok(answer),
                        VaultReply::Failed(refusal, fault) => {
                            crate::slog_warn!(
                                "local secret not released by the vault: program={program:?} code={}",
                                fault.code()
                            );
                            Err(refusal)
                        }
                    }
                }
            }
            let next = tokio::time::Instant::now() + ASK_INTERVAL;
            while tokio::time::Instant::now() < next {
                tokio::time::sleep(Duration::from_millis(25)).await;
                self.check(program)
                    .map_err(|error| open_without_aft(error, program))?;
                if deadline.is_some_and(|deadline| now_ms() >= deadline) {
                    return Err(expired(program, open_ms));
                }
            }
        }
    }

    fn settle(&self, program: Program, card: &PendingCard) -> Result<()> {
        self.db
            .lock()
            .map_err(|_| ())
            .and_then(|conn| cards::settle(&conn, &card.elicitation_id).map_err(|_| ()))
            .map_err(|()| nothing(program, NothingGiven::ApprovalNotSaved))
    }

    async fn card(
        &self,
        params: Value,
        key: Option<SealedText>,
        program: Program,
        rule: Option<RuleKey>,
        vault: Option<VaultRequest>,
        sudo_lease: Option<&SudoLease>,
    ) -> Result<(Option<Material>, HeldCard, CardLog)> {
        self.check(program)?;
        let typed = key.is_some();
        let choices: Vec<String> = params["options"]
            .as_array()
            .map(|choices| {
                choices
                    .iter()
                    .filter_map(|choice| choice["id"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let asked_at_ms = now_ms();
        let expires_at_ms = vault
            .as_ref()
            .map_or(asked_at_ms + CARD_OPEN_MS, |vault| vault.expires_at_ms);
        let request_id = vault.as_ref().map(|vault| vault.consent.request_id.clone());
        let recorded = vault.as_ref().is_none_or(|vault| vault.single_start);
        let vault = vault.map(|vault| {
            let authorization = self.authorization.clone();
            (vault.consent, authorization, self.context.stamp.clone())
        });
        let consent = self.consent.clone();
        let db = self.db.clone();
        let scope = AuthorizationStamp::from(&self.context.stamp);
        let approval_waits = self.context.approval_waits.clone();
        let log = CardLog::new(program, self.context.task_id.as_deref());
        let (send, receive) = tokio::sync::oneshot::channel();
        // Filing outlives caller cancellation: once the id arrives it is
        // durably recorded, then either handed off or immediately withdrawn.
        // Cingulate provides no recovery lookup for ordinary cards. If the
        // process crashes or the reply is lost before its id is known, the
        // card remains visible until its filed expiry (600000 ms). Without an
        // owner, its answer cannot create an AFT rule or deliver material; a
        // typed card also loses its private opening key. A card with the vault's
        // statement isn't lost: Cingulate, the approval service, finds it again
        // by the vault's request id.
        spawn_detached(&*self.consent, async move {
            let result = async {
                let id = consent
                    .request(params, key.as_ref())
                    .await
                    .map_err(|error| {
                        let error = for_program(error, program);
                        let end = match CardEnd::of(&error) {
                            end @ (CardEnd::ScopeEnded | CardEnd::RouteClosed) => end,
                            _ => CardEnd::NotFiled,
                        };
                        log.refused(end, error)
                    })?;
                log.set_request(&id);
                let waiting = approval_waits
                    .as_ref()
                    .map(|waits| waits.filed(program, expires_at_ms));
                let pending = PendingCard {
                    elicitation_id: id,
                    scope,
                    expires_at_ms,
                };
                let vault = vault.map(|(request, authorization, stamp)| VaultCard {
                    authorization,
                    stamp,
                    _hold: consent.hold_vault_card(request).map(Arc::new),
                });
                let cleanup = PendingCleanup {
                    card: Some(HeldCard {
                        pending: pending.clone(),
                        vault,
                        recorded,
                        // The vault reuses its signed request; withdrawing that
                        // card would block the same call. Keep the queue only
                        // for ordinary cards that AFT really withdraws.
                        sudo_queue: approval_waits.filter(|waits| {
                            recorded && program == Program::Sudo && waits.holds_sudo_queue()
                        }),
                    }),
                    consent,
                    db: db.clone(),
                };
                if !recorded {
                    let open = OpenCard::unrecorded(pending);
                    return Ok(FiledCard {
                        open,
                        log,
                        cleanup,
                        waiting,
                    });
                }
                let open = tokio::task::spawn_blocking(move || {
                    OpenCard::record(&**db.lock().map_err(|_| ())?, pending, key).map_err(|_| ())
                })
                .await
                .map_err(|_| ())
                .and_then(|open| open)
                .map_err(|()| log.refuse(nothing(program, NothingGiven::ApprovalNotSaved)))?;
                Ok(FiledCard {
                    open,
                    log,
                    cleanup,
                    waiting,
                })
            }
            .await;
            let _ = send.send(result);
        });
        let FiledCard {
            open,
            log,
            cleanup: mut cancellation,
            waiting,
        } = receive.await.map_err(|_| unavailable())??;
        let mut held = cancellation.card.clone().ok_or_else(unavailable)?;
        let pending = open.pending().clone();
        let id = pending.elicitation_id.clone();
        let result = self
            .wait(
                &pending,
                expires_at_ms - asked_at_ms,
                program,
                request_id.as_deref(),
                &log,
                sudo_lease,
            )
            .await;
        drop(waiting);
        let choice = match result {
            Ok(choice) => choice,
            Err(error) => {
                if held.sudo_queue.is_some()
                    && !matches!(
                        error,
                        Refusal::SecretDeclined { .. } | Refusal::SecretApprovalExpired { .. }
                    )
                {
                    // Dropping the owner starts withdrawal without releasing
                    // the next card while the previous one can still be open.
                    return Err(error);
                }
                cancellation.card.take();
                if held.vault.is_some() {
                    held.withdraw(&*self.consent).await;
                } else if error == Refusal::SecretCardLost
                    || matches!(
                        error,
                        Refusal::NothingGiven {
                            reason: NothingGiven::CardWithdrawn
                                | NothingGiven::CardUnreadable
                                | NothingGiven::AnswerNotDeleted,
                            ..
                        }
                    )
                {
                    let consent = self.consent.clone();
                    let _ = open
                        .lost(&self.db, now_ms(), move |card| {
                            let consent = consent.clone();
                            async move { consent.withdraw(&card).await }
                        })
                        .await;
                } else {
                    drop(open);
                    let outcome = self.consent.withdraw(&pending).await;
                    if outcome == Withdrawal::Replied || now_ms() >= pending.expires_at_ms {
                        let _ = self.settle(program, &pending);
                    }
                }
                return Err(error);
            }
        };
        if let Err(error) = self.check_approved(program) {
            drop(open);
            let error = log.refuse(error);
            let _ = self.check_card(program, Some(&held), &log).await;
            return Err(error);
        }
        if held.vault.is_none()
            && !choices
                .iter()
                .any(|allowed| choice.1["answered_choice_id"].as_str() == Some(allowed.as_str()))
        {
            let error = log.refuse(nothing(program, NothingGiven::AnswerInvalid));
            let _ = self.settle(program, &pending);
            return Err(error);
        }
        if typed && choice.0 != RuleDuration::Once {
            let error = log.refuse(nothing(program, NothingGiven::AnswerInvalid));
            let _ = self.settle(program, &pending);
            return Err(error);
        }
        let stored = |()| log.refuse(nothing(program, NothingGiven::ApprovalNotSaved));
        let key = self
            .db
            .lock()
            .map_err(|_| ())
            .and_then(|conn| open.settle(&conn).map_err(|_| ()))
            .map_err(stored)?;
        let value = if let Some(key) = key {
            let text = key
                .open(&id, 0, &choice.1)
                .map_err(|error| log.refused(CardEnd::TypedTextUnusable, codec_error(error)))?;
            Some(Material::new(text.to_vec()))
        } else {
            None
        };
        if let Some(rule) = rule {
            self.db
                .lock()
                .map_err(|_| ())
                .and_then(|conn| {
                    rules::grant(&conn, &pending.scope, &rule, choice.0, now_ms()).map_err(|_| ())
                })
                .map_err(stored)?;
        }
        // Keep the approved id until delivery, so a racing revocation can also
        // withdraw a card that Cingulate has just answered.
        if held.recorded {
            self.db
                .lock()
                .map_err(|_| ())
                .and_then(|conn| cards::record(&conn, &pending).map_err(|_| ()))
                .map_err(stored)?;
        }
        cancellation.card.take();
        held.sudo_queue = None;
        Ok((value, held, log))
    }

    async fn wait(
        &self,
        card: &PendingCard,
        open_ms: i64,
        program: Program,
        request_id: Option<&str>,
        log: &CardLog,
        sudo_lease: Option<&SudoLease>,
    ) -> Result<(RuleDuration, Value)> {
        let refuse = |error| {
            log.refuse(if request_id.is_some() {
                open_without_aft(error, program)
            } else {
                error
            })
        };
        let check = || self.check(program).map_err(refuse);
        let expired = || log.refuse(expired(program, open_ms));
        let invalid = || log.refuse(nothing(program, NothingGiven::AnswerInvalid));
        let mut first = true;
        let mut backoff = crate::subc::ConsentBackoff::default();
        let check_wait = || {
            check()?;
            if now_ms() >= card.expires_at_ms {
                return Err(expired());
            }
            Ok(())
        };
        let expected_kind = if request_id.is_some() {
            "secret_use"
        } else {
            "consent"
        };
        let matches_card = |record: &Value| {
            record["kind"] == expected_kind
                && record
                    .get("elicitation_id")
                    .is_none_or(|id| id.as_str() == Some(card.elicitation_id.as_str()))
                && record
                    .get("round")
                    .is_none_or(|round| round.as_u64() == Some(0))
        };
        loop {
            check_wait()?;
            let read = self.consent.read(&card.elicitation_id, first);
            tokio::pin!(read);
            let record = loop {
                tokio::select! {
                    biased;
                    () = tokio::time::sleep(Duration::from_millis(25)) => check_wait()?,
                    result = &mut read => break result,
                }
            };
            if let (Some(lease), Some(id), Ok(record)) = (sudo_lease, request_id, &record) {
                if matches_card(record)
                    && record["state"] == "answered"
                    && vault_decision(record, id) == Ok(Some("allow"))
                {
                    // The vault has a grant even if the command is no longer
                    // authorized to start by the time AFT sees the answer.
                    lease.mark();
                }
            }
            check()?;
            first = false;
            let record = match record {
                Ok(record) => record,
                Err(Refusal::SecretApprovalUnavailable) if request_id.is_none() => {
                    if let Some(error) = backoff.pause(|| check_wait().err()).await {
                        return Err(error);
                    }
                    continue;
                }
                Err(Refusal::SecretApprovalUnavailable) => {
                    return Err(refuse(Refusal::SecretCardLost))
                }
                Err(error) => return Err(refuse(for_program(error, program))),
            };
            backoff = crate::subc::ConsentBackoff::default();
            if !matches_card(&record) {
                return Err(invalid());
            }
            match record["state"].as_str() {
                Some("pending") => tokio::time::sleep(Duration::from_millis(25)).await,
                Some("expired") => return Err(expired()),
                Some("withdrawn") => {
                    return Err(log.refuse(nothing(program, NothingGiven::CardWithdrawn)));
                }
                Some("answered") => {
                    let choice = if let Some(request_id) = request_id {
                        let decision =
                            vault_decision(&record, request_id).map_err(|()| invalid())?;
                        if decision != Some("allow") {
                            // Only a real "decline" is the person's answer.
                            return Err(if decision == Some("decline") {
                                log.refuse(declined(program))
                            } else {
                                invalid()
                            });
                        }
                        "once"
                    } else {
                        record["answered_choice_id"].as_str().ok_or_else(invalid)?
                    };
                    let duration = match choice {
                        "once" | "send" => RuleDuration::Once,
                        "hour" => RuleDuration::Hour,
                        "session" => RuleDuration::Session,
                        "decline" => {
                            return Err(log.refuse(declined(program)));
                        }
                        _ => return Err(invalid()),
                    };
                    return Ok((duration, record));
                }
                _ => return Err(invalid()),
            }
        }
    }
}

/// The decision for this request on a card that AFT filed for the vault. The
/// outer error says that the answer doesn't name this request exactly once.
fn vault_decision<'a>(
    record: &'a Value,
    request_id: &str,
) -> std::result::Result<Option<&'a str>, ()> {
    let answer = &record["secret_use_answer"];
    if let Some(items) = answer["items"].as_array() {
        let mut matches = items.iter().filter(|item| item["request_id"] == request_id);
        let item = matches.next().ok_or(())?;
        if matches.next().is_some() {
            return Err(());
        }
        Ok(item["decision"].as_str())
    } else {
        Ok(answer["decision"]
            .as_str()
            .or_else(|| crate::subc::desktop_choice(record)))
    }
}

/// Only for a person's own "no".
fn declined(program: Program) -> Refusal<'static> {
    Refusal::SecretDeclined { program }
}

fn nothing(program: Program, reason: NothingGiven) -> Refusal<'static> {
    Refusal::nothing(program, reason)
}

/// The approval service's client doesn't know which program asked.
fn for_program(error: Refusal<'static>, program: Program) -> Refusal<'static> {
    match error {
        Refusal::NothingGiven { reason, .. } => nothing(program, reason),
        _ => error,
    }
}
fn unavailable() -> Refusal<'static> {
    Refusal::SecretApprovalUnavailable
}

/// AFT stops or lost the approval service, but the vault's card stays open.
fn open_without_aft(error: Refusal<'static>, program: Program) -> Refusal<'static> {
    match error {
        Refusal::SecretCardLost => nothing(program, NothingGiven::WaitInterrupted),
        error => error,
    }
}

/// When a card ends, for the end that the vault gave it.
fn card_end(vault_end_ms: Option<u64>, now_ms: i64) -> i64 {
    let end = card_end_ms(vault_end_ms, now_ms.max(0) as u64);
    i64::try_from(end).unwrap_or(i64::MAX)
}

/// Ask the vault once. `approved` says that the person already said yes.
fn vault_reply(vault: &dyn SecretUseTransport, request: &Request, approved: bool) -> VaultReply {
    let program = request.program();
    let reply = if program == Program::Git {
        vault.secret_use(request.to_params())
    } else {
        vault.secret_local_use(request)
    };
    let failed = |refusal, fault: VaultFault| {
        VaultReply::Failed(vault_failure(refusal, &fault, program, approved), fault)
    };
    let reply = match reply {
        Ok(reply) => reply,
        Err(detail)
            if request.is_program_input()
                && detail == statement::program_input::MISSING_CAPABILITY =>
        {
            return VaultReply::Answer(Answer::ProgramInputRefused(
                aft_net::local_secret::refusal::program_input::Reason::VaultTooOld,
            ));
        }
        Err(detail) => return failed(unavailable(), VaultFault::from_transport(&detail)),
    };
    let answer = statement::decode_answer(request, &reply)
        .and_then(|answer| crate::secret::vault::local_secret_outcome(request, answer));
    match answer {
        Ok(Answer::CardFiled(card)) if !card.is_open() => {
            failed(unavailable(), VaultFault::NoCardSaved)
        }
        Ok(answer) => VaultReply::Answer(answer),
        Err(
            refusal @ (Refusal::SecretApprovalUnavailable | Refusal::SecretVaultFeatureOff { .. }),
        ) if request.is_program_input() => VaultReply::Answer(Answer::ProgramInputRefused(
            aft_net::local_secret::refusal::program_input::Reason::Other(refusal),
        )),
        Err(refusal) if request.is_program_input() => {
            // The program-input decoder already classified recognized refusals.
            // A malformed program-input reply must not enter the other reply decoder.
            failed(refusal, VaultFault::UnreadableReply)
        }
        Err(refusal) => failed(refusal, statement::fault(&reply)),
    }
}

/// What the command reads about a vault that gave neither a secret nor a card.
fn vault_failure(
    refusal: Refusal<'static>,
    fault: &VaultFault,
    program: Program,
    approved: bool,
) -> Refusal<'static> {
    let reason = match (fault, &refusal) {
        // These say what the person can change, before and after a yes.
        (_, Refusal::SecretVaultFeatureOff { .. } | Refusal::SecretComputerRemoved) => {
            return refusal;
        }
        _ if fault.too_many_open() => NothingGiven::TooManyOpen,
        (VaultFault::NoRoute | VaultFault::Transport, _) if approved => NothingGiven::VaultSilent,
        (VaultFault::NoRoute | VaultFault::Transport, _) => return refusal,
        _ if approved => NothingGiven::VaultRefused,
        (VaultFault::NoCardSaved, _) => NothingGiven::VaultSavedNoCard,
        (VaultFault::UnreadableReply, _) => NothingGiven::VaultUnreadable,
        (_, Refusal::SecretCommandTooLong) => return refusal,
        (VaultFault::Refused { code, .. }, _) if code == "invalid_params" => return refusal,
        (VaultFault::Refused { .. }, _) => NothingGiven::VaultRefusedUnasked,
    };
    nothing(program, reason)
}

/// `open_ms` is how long the card could be answered.
fn expired(program: Program, open_ms: i64) -> Refusal<'static> {
    Refusal::SecretApprovalExpired {
        program,
        minutes: (open_ms.saturating_add(30_000) / 60_000).max(1) as u64,
    }
}
fn now_ms() -> i64 {
    #[cfg(test)]
    if let Ok(now) = TEST_CLOCK.try_with(|clock| clock.load(std::sync::atomic::Ordering::SeqCst)) {
        return now;
    }
    crate::secret::vault::now_ms().min(i64::MAX as u64) as i64
}

#[cfg(test)]
tokio::task_local! {
    static TEST_CLOCK: Arc<std::sync::atomic::AtomicI64>;
}
fn codec_error(error: super::sealed_text::SealedTextError) -> Refusal<'static> {
    if error.code() == "secret_approval_unavailable" {
        unavailable()
    } else {
        Refusal::SecretNotDelivered
    }
}

// Let the pinned decoder validate the legacy request. Its release predates
// card words, which are checked separately against the recorded filings.
#[cfg(test)]
pub(crate) fn validate_filed_card(
    params: &Value,
) -> std::result::Result<(), cingulate_decode::Refusal> {
    let mut params = params.clone();
    if params["kind"] == "consent" {
        params.as_object_mut().unwrap().remove("words");
    }
    cingulate_decode::ConsentRequest::decode(params).map(|_| ())
}

/// A card calls the partner a Fonso. The toolkit's full name and hyphenated
/// names such as `ssh-agent` do not name the partner.
#[cfg(test)]
pub(crate) fn says_agent(text: &str) -> bool {
    text.split("Agent Foundational Toolkit")
        .flat_map(|part| part.split(|ch: char| !(ch.is_alphanumeric() || matches!(ch, '-' | '_'))))
        .any(|word| word.eq_ignore_ascii_case("agent") || word.eq_ignore_ascii_case("agents"))
}

#[derive(Clone, Copy)]
enum Card<'a> {
    Sudo(&'a SudoRequest),
    Ssh(&'a SshTarget),
    Passphrase(&'a SshPassphraseRequest),
    Git(&'a GitRequest),
}

fn validate_card_text(context: &Context, card: Card<'_>) -> Result<()> {
    use statement::{validate_display_text as text, MAX_SUDO_TEXT_BYTES, MAX_WORKDIR_BYTES};
    statement::quote_argv(&context.argv)?;
    text(&context.workdir, MAX_WORKDIR_BYTES)?;
    text(&context.purpose, MAX_SUDO_TEXT_BYTES)?;
    match card {
        Card::Sudo(request) => {
            text(&request.expects, MAX_SUDO_TEXT_BYTES)?;
            text(&request.computer, MAX_SUDO_TEXT_BYTES)?;
            text(&request.invoking_user, 32)?;
            text(&request.target_user, 32)?;
        }
        Card::Ssh(target) => validate_ssh_text(target)?,
        Card::Passphrase(request) => {
            validate_ssh_text(&request.target)?;
            text(&request.file, MAX_WORKDIR_BYTES)?;
        }
        Card::Git(request) => {
            text(&request.target.host, MAX_SUDO_TEXT_BYTES)?;
            text(&request.target.path, MAX_WORKDIR_BYTES)?;
        }
    }
    Ok(())
}

fn validate_ssh_text(target: &SshTarget) -> Result<()> {
    statement::validate_display_text(&target.user, 32)?;
    statement::validate_display_text(&target.host, statement::MAX_SUDO_TEXT_BYTES)
}

fn vault_card(context: &Context, approval: &ApprovalRequest) -> Value {
    crate::secret::request_params(&vault_consent(context, approval))
}

fn vault_consent(context: &Context, approval: &ApprovalRequest) -> SecretConsentRequest {
    SecretConsentRequest {
        scope: SecretScope::from_stamp(&context.stamp),
        project_root: context.project_root.clone(),
        session: context.session.clone(),
        label: String::new(),
        request_id: approval.request_id.clone(),
        statement_b64url: approval.statement_b64url.clone(),
        expires_at_ms: Some(approval.expires_at_ms),
    }
}

fn vault_request(
    context: &Context,
    approval: &ApprovalRequest,
    program: Program,
) -> Result<VaultRequest> {
    if i64::try_from(approval.expires_at_ms).is_err() {
        return Err(nothing(program, NothingGiven::VaultUnreadable));
    }
    Ok(VaultRequest {
        consent: vault_consent(context, approval),
        expires_at_ms: card_end(Some(approval.expires_at_ms), now_ms()),
        single_start: false,
    })
}

struct Runtime {
    transport: Arc<dyn crate::subc::ConsentTransport>,
    handle: tokio::runtime::Handle,
    lost: tokio::sync::watch::Sender<bool>,
    ready: tokio::sync::watch::Sender<bool>,
}

static RUNTIME: Mutex<Option<Runtime>> = Mutex::new(None);

pub(crate) fn install_shell_provider() {
    use aft_engine::local_secret::approval::Provider;
    aft_engine::local_secret::approval::install_provider(Provider {
        consent: production_consent,
        sudo: |sources, request| Box::pin(async move { broker_for(sources).sudo(request).await }),
        program_input: |sources, request| {
            Box::pin(async move { broker_for(sources).program_input(request).await })
        },
        ssh_sign: |sources, request| {
            Box::pin(async move { broker_for(sources).ssh_sign(request).await })
        },
        git: |sources, request| Box::pin(async move { broker_for(sources).git(request).await }),
    });
}

/// Call this on the daemon's own runtime, which outlives every command.
pub(crate) fn install_transport(transport: Arc<dyn crate::subc::ConsentTransport>) {
    install_shell_provider();
    let mut runtime = RUNTIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(previous) = runtime.take() {
        previous.lost.send_replace(true);
    }
    *runtime = Some(Runtime {
        transport,
        handle: tokio::runtime::Handle::current(),
        lost: tokio::sync::watch::channel(false).0,
        ready: tokio::sync::watch::channel(false).0,
    });
}

pub(crate) fn broker_for(sources: aft_engine::local_secret::approval::Broker) -> Broker {
    Broker::new(
        sources.context,
        sources.db,
        sources.authorization,
        sources.consent,
        sources.vault,
        sources.signer,
        sources.helper,
        sources.lost,
    )
}

pub(crate) struct RuntimeGuard(Option<tokio::sync::watch::Sender<bool>>);
impl Drop for RuntimeGuard {
    fn drop(&mut self) {
        if let Some(lost) = &self.0 {
            lost.send_replace(true);
        }
    }
}

pub(crate) fn runtime_guard() -> RuntimeGuard {
    RuntimeGuard(
        RUNTIME
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|runtime| runtime.lost.clone()),
    )
}

/// The transport is installed before recovery; new cards wait for recovery to
/// finish so an earlier process's card can never authorize a new operation.
pub(crate) async fn startup(db: CardDb) -> Result<()> {
    startup_with_vault(db, || {
        crate::secret::transport::for_start_recovery()
            .map(|vault| Arc::new(vault) as Arc<dyn SecretUseTransport>)
    })
    .await
}

async fn startup_with_vault(
    db: CardDb,
    vault: impl Fn() -> Option<Arc<dyn SecretUseTransport>>,
) -> Result<()> {
    let (transport, ready, lost) = {
        let runtime = RUNTIME.lock().map_err(|_| unavailable())?;
        let runtime = runtime.as_ref().ok_or_else(unavailable)?;
        (
            runtime.transport.clone(),
            runtime.ready.clone(),
            runtime.lost.subscribe(),
        )
    };
    // Every start has an ID of its own, so an old one can't authorize a new
    // one. New questions therefore wait only for AFT's own old cards.
    let old_starts = async {
        let mut pause = Duration::from_secs(1);
        loop {
            match program_input_recovery::recover(&db, &vault).await {
                Ok(false) => return,
                Ok(true) => {}
                Err(_) => {
                    tracing::warn!("could not cancel the program-input starts of an earlier run");
                    return;
                }
            }
            if *lost.borrow() {
                return;
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(Duration::from_secs(30));
        }
    };
    let old_cards = async {
        loop {
            let transport = transport.clone();
            let recovery = cards::withdraw_pending(&db, now_ms(), move |card| {
                let transport = transport.clone();
                async move {
                    match raw_call(
                        &transport,
                        card.scope.selector(),
                        PathBuf::new(),
                        String::new(),
                        "consent.withdraw",
                        super::sealed_text::release_params(&card.elicitation_id),
                    )
                    .await
                    {
                        Ok(_)
                        | Err(
                            crate::subc::ConsentError::Refused { .. }
                            | crate::subc::ConsentError::ScopeGone(_),
                        ) => Withdrawal::Replied,
                        Err(_) => Withdrawal::Unavailable,
                    }
                }
            })
            .await
            .map_err(|_| unavailable())?;
            if recovery.retry == 0 {
                ready.send_replace(true);
                return Ok(());
            }
            if *lost.borrow() {
                return Err(Refusal::SecretCardLost);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    };
    let (old_cards, ()) = tokio::join!(old_cards, old_starts);
    old_cards
}

pub(crate) fn ready_without_recovery() {
    if let Some(runtime) = RUNTIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
    {
        runtime.ready.send_replace(true);
    }
}

/// Production consent only. The user's ssh agent, credential helper and vault
/// transport remain injected by the verified helper setup. Constructing this
/// adapter never probes those sources.
pub fn production_consent(
    context: &Context,
) -> Result<(Arc<dyn Consent>, tokio::sync::watch::Receiver<bool>)> {
    let runtime = RUNTIME.lock().map_err(|_| unavailable())?;
    let runtime = runtime.as_ref().ok_or_else(unavailable)?;
    let typed = crate::subc::SealedTextConsent::new(crate::subc::SealedTextConsentContext {
        scope: SecretScope::from_stamp(&context.stamp),
        project_root: context.project_root.clone(),
        session: context.session.clone(),
    })
    .map_err(typed_error)?;
    Ok((
        Arc::new(ProductionConsent {
            typed,
            transport: runtime.transport.clone(),
            runtime: runtime.handle.clone(),
            context: context.clone(),
            ready: runtime.ready.subscribe(),
            lost: runtime.lost.clone(),
        }),
        runtime.lost.subscribe(),
    ))
}

struct ProductionConsent {
    typed: crate::subc::SealedTextConsent,
    transport: Arc<dyn crate::subc::ConsentTransport>,
    runtime: tokio::runtime::Handle,
    context: Context,
    ready: tokio::sync::watch::Receiver<bool>,
    lost: tokio::sync::watch::Sender<bool>,
}

fn raw_call<'a>(
    transport: &'a Arc<dyn crate::subc::ConsentTransport>,
    scope: subc_protocol::scope::ScopeSelector,
    project_root: PathBuf,
    session: String,
    method: &'static str,
    params: Value,
) -> crate::subc::ConsentFuture {
    let call = crate::subc::ConsentCall::new(
        scope,
        project_root,
        session,
        method,
        params,
        Duration::from_secs(10),
    );
    let transport = transport.clone();
    Box::pin(async move {
        crate::subc::card_words::file(&*transport, call, |call| async {
            tokio::time::timeout(call.timeout, transport.call(call))
                .await
                .map_err(|_| {
                    crate::subc::ConsentError::Unavailable("consent request timed out".into())
                })?
        })
        .await
    })
}

#[cfg(test)]
mod tests {
    mod card_log;
    #[cfg(unix)]
    mod program_input_recovery;

    use super::super::statement::fake::{Duration as VaultDuration, Record, StrictVault};
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};

    mod sudo_grants;
    mod vault_filed_cards;
    mod vault_statement_cards;

    type Scope = Authorization;

    fn ended(program: Program) -> Refusal<'static> {
        nothing(program, NothingGiven::AskerEnded)
    }

    struct Sources {
        agent: AtomicUsize,
        helper: AtomicUsize,
        configured: AtomicBool,
        empty: AtomicBool,
        clock_jump: Mutex<Option<(Arc<AtomicI64>, i64)>>,
    }
    impl Default for Sources {
        fn default() -> Self {
            Self {
                agent: AtomicUsize::new(0),
                helper: AtomicUsize::new(0),
                configured: AtomicBool::new(true),
                empty: AtomicBool::new(false),
                clock_jump: Mutex::new(None),
            }
        }
    }
    impl SshSigner for Sources {
        fn agent_sign<'a>(&'a self, key: &'a [u8], data: &'a [u8]) -> ApprovalFuture<'a, Material> {
            Box::pin(async move {
                assert!(key == b"public" || key == b"other-public");
                assert_eq!(data, b"validated-userauth");
                self.agent.fetch_add(1, Ordering::SeqCst);
                if let Some((clock, now)) = self.clock_jump.lock().unwrap().take() {
                    clock.store(now, Ordering::SeqCst);
                }
                Ok(Material::new(b"signature".to_vec()))
            })
        }
        fn file_sign<'a>(
            &'a self,
            _: &'a str,
            _: &'a [u8],
            _: &'a [u8],
            _: Material,
        ) -> ApprovalFuture<'a, Material> {
            Box::pin(async { Err(Refusal::SecretNotDelivered) })
        }
    }
    impl CredentialHelper for Sources {
        fn configured(&self) -> bool {
            self.configured.load(Ordering::SeqCst)
        }
        fn fill<'a>(
            &'a self,
            target: &'a ProxyTarget,
            path: &'a str,
        ) -> ApprovalFuture<'a, Option<Credential>> {
            Box::pin(async move {
                assert_eq!(target.host, "example.test");
                assert_eq!(path, "org/repo.git");
                self.helper.fetch_add(1, Ordering::SeqCst);
                Ok((!self.empty.load(Ordering::SeqCst)).then(|| Credential {
                    username: Zeroizing::new(b"fake-user".to_vec()),
                    password: Material::new(b"fake-token".to_vec()),
                }))
            })
        }
    }

    struct Cards {
        requests: Mutex<Vec<Value>>,
        withdrawals: Mutex<Vec<PendingCard>>,
        mode: Mutex<String>,
        scope: Arc<Scope>,
        vault: Arc<StrictVault>,
        entered: tokio::sync::Notify,
        reading: tokio::sync::Notify,
        release: tokio::sync::Notify,
        withdrawal_entered: tokio::sync::Notify,
        withdrawal_release: tokio::sync::Notify,
        withdrawn: tokio::sync::Notify,
    }
    impl Consent for Cards {
        fn request<'a>(
            &'a self,
            params: Value,
            key: Option<&'a SealedText>,
        ) -> ApprovalFuture<'a, String> {
            Box::pin(async move {
                validate_filed_card(&params).map_err(|_| unavailable())?;
                if let Some(key) = key {
                    assert_eq!(params["inputs"], json!([key.input()]));
                }
                if *self.mode.lock().unwrap() == "unavailable" {
                    return Err(unavailable());
                }
                self.requests.lock().unwrap().push(params);
                self.entered.notify_one();
                let mode = self.mode.lock().unwrap().clone();
                if mode == "filing-hold" {
                    self.release.notified().await;
                }
                if mode == "lost-reply" {
                    return Err(unavailable());
                }
                Ok(format!("el_{}", self.requests.lock().unwrap().len()))
            })
        }
        fn read<'a>(&'a self, id: &'a str, _: bool) -> ApprovalFuture<'a, Value> {
            Box::pin(async move {
                self.reading.notify_one();
                let mode = self.mode.lock().unwrap().clone();
                if mode == "hold" {
                    self.release.notified().await;
                }
                if mode == "disconnect" {
                    return Err(Refusal::SecretCardLost);
                }
                if mode == "restart" {
                    *self.mode.lock().unwrap() = String::new();
                    return Err(unavailable());
                }
                let index: usize = id.strip_prefix("el_").unwrap().parse().unwrap();
                let params = self.requests.lock().unwrap()[index - 1].clone();
                if mode == "revoke" {
                    self.scope.revoke();
                }
                if mode == "expired" {
                    return Ok(json!({"kind":params["kind"],"state":"expired"}));
                }
                if params["kind"] == "secret_use" {
                    let request_id = params["secret_use"]["items"][0]["request_id"]
                        .as_str()
                        .unwrap();
                    if !mode.ends_with("decline") {
                        use base64::Engine;
                        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
                            .decode(
                                params["secret_use"]["items"][0]["statement_b64url"]
                                    .as_str()
                                    .unwrap(),
                            )
                            .unwrap();
                        let statement: Value = serde_json::from_slice(&bytes).unwrap();
                        let duration = if statement["durations"].as_array().unwrap().len() == 1 {
                            VaultDuration::Once
                        } else {
                            VaultDuration::Hour
                        };
                        self.vault.approve(request_id, duration).unwrap();
                    }
                    if mode.starts_with("desktop") {
                        let choice = mode.strip_prefix("desktop-").unwrap();
                        return Ok(
                            json!({"kind":"secret_use","state":"answered","answered_choice_id":choice,"answered_surface":"operator_app"}),
                        );
                    }
                    return Ok(
                        json!({"kind":"secret_use","state":"answered","secret_use_answer":{"items":[{"request_id":request_id,"decision":if mode == "decline" {"decline"} else {"allow"}}],"duration":"hour"}}),
                    );
                }
                let choice = match mode.as_str() {
                    "decline" | "decline-withdraw-hold" => "decline",
                    "hour" => "hour",
                    "session" => "session",
                    "bad-choice" => "send",
                    _ if params.get("inputs").is_some() => "send",
                    _ => "once",
                };
                let mut record = super::super::sealed_text::fixtures::fixture_record();
                record["elicitation_id"] = json!(id);
                record["answered_choice_id"] = json!(choice);
                Ok(record)
            })
        }
        fn withdraw<'a>(
            &'a self,
            card: &'a PendingCard,
        ) -> Pin<Box<dyn Future<Output = Withdrawal> + Send + 'a>> {
            Box::pin(async move {
                self.withdrawals.lock().unwrap().push(card.clone());
                self.withdrawal_entered.notify_one();
                let mode = self.mode.lock().unwrap().clone();
                if mode == "withdraw-hold" || mode == "decline-withdraw-hold" {
                    self.withdrawal_release.notified().await;
                }
                self.withdrawn.notify_one();
                Withdrawal::Replied
            })
        }
    }

    struct Fixture {
        _root: tempfile::TempDir,
        broker: Broker,
        scope: Arc<Scope>,
        cards: Arc<Cards>,
        sources: Arc<Sources>,
        vault: Arc<StrictVault>,
        lost: tokio::sync::watch::Sender<bool>,
    }
    fn context() -> Context {
        Context {
            stamp: serde_json::from_value(json!({"owner":{"kind":"reserved","module_id":"prefrontal-core"},"kind":"worker","ref":"fake-agent","scope_epoch":7,"owner_authorized":true})).unwrap(),
            project_root: PathBuf::from("/work/project"), session: "fake-session".into(), task_id: Some("bash-fake".into()), argv: vec!["ssh".into(), "alice@example.test".into()], workdir: "/work/project".into(), purpose: "Inspect the fake deployment".into(),
            approval_waits: None,
        }
    }
    fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let db = Arc::new(crate::db::DbMutex::new(
            crate::db::open(&root.path().join("aft.db")).unwrap(),
        ));
        let scope = Arc::new(Authorization::new(&context().stamp));
        let vault = Arc::new(StrictVault::default());
        let cards = Arc::new(Cards {
            requests: Mutex::new(Vec::new()),
            withdrawals: Mutex::new(Vec::new()),
            mode: Mutex::new("once".into()),
            scope: scope.clone(),
            vault: vault.clone(),
            entered: Default::default(),
            reading: Default::default(),
            release: Default::default(),
            withdrawal_entered: Default::default(),
            withdrawal_release: Default::default(),
            withdrawn: Default::default(),
        });
        let sources = Arc::new(Sources::default());
        let (lost, receiver) = tokio::sync::watch::channel(false);
        let mut broker = Broker::new(
            context(),
            db,
            scope.clone(),
            cards.clone(),
            vault.clone(),
            sources.clone(),
            sources.clone(),
            receiver,
        );
        broker.sudo_grants = Arc::default();
        Fixture {
            _root: root,
            broker,
            scope,
            cards,
            sources,
            vault,
            lost,
        }
    }

    fn sudo() -> SudoRequest {
        SudoRequest {
            door_display: None,
            target_user: "root".into(),
            invoking_user: "alice".into(),
            computer: "fake-computer".into(),
            expects: "The fake change succeeds".into(),
            undoable: Undoable::Unknown,
        }
    }
    fn target() -> SshTarget {
        SshTarget {
            user: "alice".into(),
            host: "example.test".into(),
            port: 22,
        }
    }
    fn ssh() -> SshSignRequest {
        SshSignRequest {
            source: SshKey::Agent,
            public_key: b"public".to_vec(),
            data: b"validated-userauth".to_vec(),
            target: target(),
        }
    }
    fn git() -> GitRequest {
        GitRequest {
            source_unavailable: false,
            only_source: None,
            target: ProxyTarget {
                host: "example.test".into(),
                path: "org/repo".into(),
            },
            operation: GitOperation::Push,
            request_path: "/org/repo.git/info/refs".into(),
            credential_path: "org/repo.git".into(),
        }
    }
    fn deposit_sudo(f: &Fixture) {
        f.vault
            .deposit(Record::Sudo {
                target: SudoTarget {
                    user: "root".into(),
                },
                password: Material::new(b"fake-password".to_vec()),
            })
            .unwrap();
    }

    #[tokio::test]
    async fn sudo_takes_an_answer_from_the_app_on_this_computer() {
        let f = fixture();
        deposit_sudo(&f);
        *f.cards.mode.lock().unwrap() = "desktop-allow".into();
        let value = f.broker.sudo(sudo()).await.unwrap();
        value
            .deliver(|value| assert_eq!(value.expose(), b"fake-password"))
            .await
            .unwrap();
        *f.cards.mode.lock().unwrap() = "desktop-decline".into();
        assert_eq!(
            f.broker.sudo(sudo()).await.err(),
            Some(declined(Program::Sudo))
        );
    }

    #[tokio::test]
    async fn sudo_vault_first_fresh_once_approval_for_each_command() {
        let f = fixture();
        deposit_sudo(&f);
        for _ in 0..2 {
            let value = f.broker.sudo(sudo()).await.unwrap();
            assert!(
                value.test_state().0.is_none(),
                "ordinary approval must not fetch material"
            );
            assert!(value.test_state().1);
            value
                .deliver(|value| assert_eq!(value.expose(), b"fake-password"))
                .await
                .unwrap();
        }
        let cards = f.cards.requests.lock().unwrap();
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0]["kind"], "secret_use");
        assert_eq!(f.sources.agent.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn sudo_password_framing_accepts_short_values_and_caps_the_sudo_line() {
        for bytes in [
            Vec::new(),
            b"x".to_vec(),
            vec![b'x'; 1022],
            vec![0x80, 0xff, b'x'],
        ] {
            let value = Material::new(bytes.clone());
            validate_sudo_password(&value).unwrap();
            assert_eq!(value.expose(), bytes);
        }
        for bytes in [
            vec![b'x'; 1023],
            b"x\ny".to_vec(),
            b"x\ry".to_vec(),
            b"x\0y".to_vec(),
        ] {
            assert_eq!(
                validate_sudo_password(&Material::new(bytes)),
                Err(Refusal::SecretNotDelivered)
            );
        }
    }

    #[tokio::test]
    async fn sudo_not_found_uses_new_typed_card_and_never_uses_a_rule() {
        let f = fixture();
        for _ in 0..2 {
            assert!(matches!(
                f.broker.sudo(sudo()).await,
                Err(Refusal::SecretNotDelivered)
            ));
        }
        let cards = f.cards.requests.lock().unwrap();
        assert_eq!(cards.len(), 2);
        assert_eq!(
            cards[0]["inputs"][0]["label"],
            "Password for alice on fake-computer"
        );
        assert_eq!(cards[0]["prompt"], "Runs as the administrator and outside the sandbox, with full access to the whole computer. The password is used for this command only, and the Fonso never sees it.");
        assert_ne!(cards[0]["inputs"], cards[1]["inputs"]);
    }

    #[tokio::test]
    async fn typed_card_opens_tagged_answer_using_the_owned_one_shot_key() {
        let f = fixture();
        let key =
            super::super::sealed_text::fixtures::fixture_key_for("password", "Password", 4096);
        let params = encode_card(&f.broker.context, Card::Sudo(&sudo()), Some(&key)).unwrap();
        let (value, card, log) = f
            .broker
            .card(params, Some(key), Program::Sudo, None, None, None)
            .await
            .unwrap();
        f.broker
            .approved(value.unwrap(), Program::Sudo, Some(card), log)
            .await
            .unwrap()
            .deliver(|value| assert_eq!(value.expose(), b"invented-sudo-password"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn ssh_hour_rule_covers_only_same_key_target_scope_and_epoch() {
        let mut f = fixture();
        *f.cards.mode.lock().unwrap() = "hour".into();
        f.broker
            .ssh_sign(ssh())
            .await
            .unwrap()
            .deliver(drop)
            .await
            .unwrap();
        f.broker
            .ssh_sign(ssh())
            .await
            .unwrap()
            .deliver(drop)
            .await
            .unwrap();
        assert_eq!(f.cards.requests.lock().unwrap().len(), 1);
        let base = RuleKey::Ssh {
            user: "alice".into(),
            host: "example.test".into(),
            port: 22,
            public_key: b"public".to_vec(),
        };
        let scope = AuthorizationStamp::from(&f.broker.context.stamp);
        let conn = f.broker.db.lock().unwrap();
        for (host, key) in [
            ("other.test", b"public".to_vec()),
            ("example.test", b"other-public".to_vec()),
        ] {
            let other = RuleKey::Ssh {
                user: "alice".into(),
                host: host.into(),
                port: 22,
                public_key: key,
            };
            assert!(!rules::matches(&conn, &scope, &other, now_ms(), |_| true).unwrap());
        }
        assert!(rules::matches(&conn, &scope, &base, now_ms(), |_| true).unwrap());
        drop(conn);
        let mut other_host = ssh();
        other_host.target.host = "other.test".into();
        f.broker
            .ssh_sign(other_host)
            .await
            .unwrap()
            .deliver(drop)
            .await
            .unwrap();
        let mut other_key = ssh();
        other_key.public_key = b"other-public".to_vec();
        f.broker
            .ssh_sign(other_key)
            .await
            .unwrap()
            .deliver(drop)
            .await
            .unwrap();
        f.broker.context.stamp.scope_ref = "other-scope".into();
        f.broker.authorization = Arc::new(Authorization::new(&f.broker.context.stamp));
        f.broker
            .ssh_sign(ssh())
            .await
            .unwrap()
            .deliver(drop)
            .await
            .unwrap();
        f.broker.context.stamp.scope_ref = scope.scope_ref;
        f.broker.context.stamp.scope_epoch = 8;
        f.scope.set_epoch(8);
        f.broker.authorization = f.scope.clone();
        f.broker
            .ssh_sign(ssh())
            .await
            .unwrap()
            .deliver(drop)
            .await
            .unwrap();
        assert_eq!(f.cards.requests.lock().unwrap().len(), 5);
    }

    #[tokio::test]
    async fn ssh_vault_fresh_requests_use_its_live_hour_grant_without_another_card() {
        let f = fixture();
        f.vault
            .deposit(Record::Ssh {
                target: target(),
                credential_id: "signing:fake-key".into(),
                signature: Material::new(b"fake-vault-signature".to_vec()),
            })
            .unwrap();
        for _ in 0..2 {
            let mut request = ssh();
            request.source = SshKey::Vault {
                credential_id: "signing:fake-key".into(),
            };
            f.broker
                .ssh_sign(request)
                .await
                .unwrap()
                .deliver(|value| assert_eq!(value.expose(), b"fake-vault-signature"))
                .await
                .unwrap();
        }
        assert_eq!(f.cards.requests.lock().unwrap().len(), 1);
        assert_eq!(f.sources.agent.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn ssh_passphrase_never_borrows_a_source_a_rule_or_reuses_a_card() {
        let f = fixture();
        *f.cards.mode.lock().unwrap() = "hour".into();
        f.broker
            .ssh_sign(ssh())
            .await
            .unwrap()
            .deliver(drop)
            .await
            .unwrap();
        *f.cards.mode.lock().unwrap() = "once".into();
        for _ in 0..2 {
            assert!(matches!(
                f.broker
                    .ssh_passphrase(SshPassphraseRequest {
                        file: "/home/alice/.ssh/fake".into(),
                        target: target()
                    })
                    .await,
                Err(Refusal::SecretNotDelivered)
            ));
        }
        assert_eq!(f.cards.requests.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn git_fetch_rule_does_not_cover_push() {
        let f = fixture();
        *f.cards.mode.lock().unwrap() = "hour".into();
        for _ in 0..2 {
            let mut request = git();
            request.operation = GitOperation::Fetch;
            f.broker
                .git(request)
                .await
                .unwrap()
                .unwrap()
                .deliver(drop)
                .await
                .unwrap();
        }
        assert_eq!(f.cards.requests.lock().unwrap().len(), 1);
        f.broker
            .git(git())
            .await
            .unwrap()
            .unwrap()
            .deliver(drop)
            .await
            .unwrap();
        assert_eq!(f.cards.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn git_helper_before_vault_empty_helper_falls_back_and_not_found_names_the_helper() {
        let f = fixture();
        f.broker
            .git(git())
            .await
            .unwrap()
            .unwrap()
            .deliver(|value| assert_eq!(value.password.expose(), b"fake-token"))
            .await
            .unwrap();
        assert_eq!(f.cards.requests.lock().unwrap().len(), 1);
        f.sources.empty.store(true, Ordering::SeqCst);
        assert_eq!(
            f.broker.git(git()).await.err().map(|error| error.render()),
            Some("Git's credential helper has no login for this site, so nothing was sent.".into())
        );
        assert_eq!(f.sources.helper.load(Ordering::SeqCst), 2);
        assert_eq!(f.cards.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn git_no_helper_goes_straight_to_vault_and_never_adds_prose() {
        let f = fixture();
        f.sources.configured.store(false, Ordering::SeqCst);
        f.vault
            .deposit(Record::Proxy {
                target: ProxyTarget {
                    host: "example.test".into(),
                    path: "/org/repo.git".into(),
                },
                location: "authorization_basic:alice".into(),
                token: Material::new(vec![b':', 255]),
            })
            .unwrap();
        f.broker
            .git(git())
            .await
            .unwrap()
            .unwrap()
            .deliver(|value| {
                assert_eq!(value.username.as_slice(), b"alice");
                assert_eq!(value.password.expose(), &[b':', 255]);
            })
            .await
            .unwrap();
        let cards = f.cards.requests.lock().unwrap();
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].as_object().unwrap().len(), 2);
        assert_eq!(f.sources.helper.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn git_handover_reacquires_only_the_original_source() {
        use aft_net::local_secret::operations::GitCredentialSource::{Helper, Vault};
        let f = fixture();
        f.vault
            .deposit(Record::Proxy {
                target: ProxyTarget {
                    host: "example.test".into(),
                    path: "/org/repo.git".into(),
                },
                location: "authorization_basic:alice".into(),
                token: Material::new(b"vault-token".to_vec()),
            })
            .unwrap();
        let mut request = git();
        request.only_source = Some(Vault);
        let approved = f.broker.git(request).await.unwrap().unwrap();
        assert_eq!(approved.git_source(), Some(Vault));
        approved
            .deliver(|value| assert_eq!(value.password.expose(), b"vault-token"))
            .await
            .unwrap();
        assert_eq!(f.sources.helper.load(Ordering::SeqCst), 0);
        let mut request = git();
        request.only_source = Some(Helper);
        let approved = f.broker.git(request).await.unwrap().unwrap();
        assert_eq!(approved.git_source(), Some(Helper));
        approved
            .deliver(|value| assert_eq!(value.password.expose(), b"fake-token"))
            .await
            .unwrap();
        f.sources.empty.store(true, Ordering::SeqCst);
        let mut request = git();
        request.only_source = Some(Helper);
        assert_eq!(
            f.broker
                .git(request)
                .await
                .err()
                .map(|error| error.render()),
            Some("Git's credential helper has no login for this site, so nothing was sent.".into())
        );
    }

    #[tokio::test]
    async fn git_lookup_is_not_an_approval_wait_until_a_card_is_filed() {
        let mut f = fixture();
        let waits = aft_net::local_secret::approval_wait::ApprovalWaits::default();
        f.broker.context.approval_waits = Some(waits.clone());

        f.sources.configured.store(false, Ordering::SeqCst);
        assert!(f.broker.git(git()).await.unwrap().is_none());
        assert!(!waits.has_open_card(now_ms()));
        assert!(f.cards.requests.lock().unwrap().is_empty());

        f.sources.configured.store(true, Ordering::SeqCst);
        *f.cards.mode.lock().unwrap() = "filing-hold".into();
        let mut call = Box::pin(f.broker.git(git()));
        tokio::select! {
            _ = f.cards.entered.notified() => {},
            _ = &mut call => panic!("the filing reply is still held"),
        }
        assert!(!waits.has_open_card(now_ms()));

        *f.cards.mode.lock().unwrap() = "hold".into();
        f.cards.release.notify_one();
        tokio::select! {
            _ = f.cards.reading.notified() => {},
            _ = &mut call => panic!("the card answer is still held"),
        }
        assert!(waits.has_open_card(now_ms()));
        f.cards.release.notify_one();
        assert!(call.await.unwrap().is_some());
        assert!(!waits.has_open_card(now_ms()));
    }

    async fn revoked_while_open(program: Program, epoch: bool) {
        let f = fixture();
        deposit_sudo(&f);
        *f.cards.mode.lock().unwrap() = "hold".into();
        let operation = async {
            match program {
                Program::Sudo => f.broker.sudo(sudo()).await.map(|_| ()),
                Program::Ssh => f.broker.ssh_sign(ssh()).await.map(|_| ()),
                Program::Git => f.broker.git(git()).await.map(|_| ()),
                Program::Door => unreachable!("the door does not use vault delivery"),
            }
        };
        let revoke = async {
            tokio::time::timeout(Duration::from_secs(2), f.cards.entered.notified())
                .await
                .expect("card must be filed before barrier");
            if epoch {
                f.scope.set_epoch(8);
            } else {
                f.scope.revoke();
            }
        };
        let (result, ()) = tokio::join!(operation, revoke);
        assert_eq!(result.err(), Some(ended(program)));
        assert_eq!(f.cards.withdrawals.lock().unwrap().len(), 1);
        assert_eq!(f.sources.agent.load(Ordering::SeqCst), 0);
        assert_eq!(f.sources.helper.load(Ordering::SeqCst), 0);
        assert!(!*f.lost.borrow(), "lifetime remains live");
    }
    #[tokio::test]
    async fn sudo_revoked_while_card_open() {
        revoked_while_open(Program::Sudo, false).await;
        revoked_while_open(Program::Sudo, true).await;
    }
    #[tokio::test]
    async fn ssh_revoked_while_card_open() {
        revoked_while_open(Program::Ssh, false).await;
        revoked_while_open(Program::Ssh, true).await;
    }
    #[tokio::test]
    async fn git_revoked_while_card_open() {
        revoked_while_open(Program::Git, false).await;
        revoked_while_open(Program::Git, true).await;
    }

    async fn revoked_before_delivery(program: Program, epoch: bool) {
        let f = fixture();
        deposit_sudo(&f);
        let delivered = AtomicBool::new(false);
        let mut approved = match program {
            Program::Door => unreachable!("the door does not use vault delivery"),
            Program::Sudo => f.broker.sudo(sudo()).await.unwrap(),
            Program::Ssh => f.broker.ssh_sign(ssh()).await.unwrap(),
            Program::Git => {
                let approved = f.broker.git(git()).await.unwrap().unwrap();
                if epoch {
                    f.scope.set_epoch(8);
                } else {
                    f.scope.revoke();
                }
                assert_eq!(
                    approved
                        .deliver(|_| delivered.store(true, Ordering::SeqCst))
                        .await
                        .err(),
                    Some(ended(program))
                );
                assert!(!delivered.load(Ordering::SeqCst));
                assert_eq!(f.cards.withdrawals.lock().unwrap().len(), 1);
                return;
            }
        };
        if epoch {
            f.scope.set_epoch(8);
        } else {
            f.scope.revoke();
        }
        if program == Program::Sudo {
            let marker = f._root.path().join("command-side-marker");
            let script = f._root.path().join("fake-sudo");
            std::fs::write(&script, "#!/bin/sh\n: > \"$1\"\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            assert_eq!(
                approved
                    .spawn_sudo(|| {
                        delivered.store(true, Ordering::SeqCst);
                        // The fake sudo writes a marker without ever invoking askpass.
                        std::process::Command::new(&script)
                            .arg(&marker)
                            .status()
                            .unwrap()
                    })
                    .await
                    .err(),
                Some(ended(program))
            );
            assert!(!marker.exists());
            assert!(!delivered.load(Ordering::SeqCst));
            assert_eq!(f.cards.withdrawals.lock().unwrap().len(), 1);
            assert!(!*f.lost.borrow());
            return;
        }
        assert_eq!(
            approved
                .deliver(|_| delivered.store(true, Ordering::SeqCst))
                .await
                .err(),
            Some(ended(program))
        );
        assert!(!delivered.load(Ordering::SeqCst));
        assert_eq!(f.cards.withdrawals.lock().unwrap().len(), 1);
        assert!(
            !*f.lost.borrow(),
            "lifetime remains live; sudo spawn closure never ran"
        );
    }
    #[tokio::test]
    async fn sudo_revoked_after_approval_before_spawn() {
        revoked_before_delivery(Program::Sudo, false).await;
        revoked_before_delivery(Program::Sudo, true).await;
    }
    #[tokio::test]
    async fn ssh_revoked_after_approval_before_delivery() {
        revoked_before_delivery(Program::Ssh, false).await;
        revoked_before_delivery(Program::Ssh, true).await;
    }
    #[tokio::test]
    async fn git_revoked_after_approval_before_delivery() {
        revoked_before_delivery(Program::Git, false).await;
        revoked_before_delivery(Program::Git, true).await;
    }

    #[tokio::test]
    async fn decline_expiry_unavailable_and_disconnect_are_distinct() {
        for (mode, expected) in [
            ("decline", declined(Program::Ssh)),
            ("expired", expired(Program::Ssh, CARD_OPEN_MS)),
            ("unavailable", unavailable()),
            ("disconnect", Refusal::SecretCardLost),
        ] {
            let f = fixture();
            *f.cards.mode.lock().unwrap() = mode.into();
            assert_eq!(f.broker.ssh_sign(ssh()).await.err(), Some(expected));
            assert_eq!(f.sources.agent.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn consent_restart_plain_ssh_keeps_waiting_on_its_filed_card() {
        let f = fixture();
        *f.cards.mode.lock().unwrap() = "restart".into();
        let approval = f.broker.ssh_sign(ssh()).await;
        assert!(approval.is_ok(), "{:?}", approval.err());
        assert_eq!(f.cards.requests.lock().unwrap().len(), 1);
        assert!(f.cards.withdrawals.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn only_an_offered_choice_can_authorize_a_card() {
        let f = fixture();
        *f.cards.mode.lock().unwrap() = "bad-choice".into();
        assert_eq!(
            f.broker.ssh_sign(ssh()).await.err(),
            Some(nothing(Program::Ssh, NothingGiven::AnswerInvalid))
        );
        assert_eq!(f.sources.agent.load(Ordering::SeqCst), 0);
        *f.cards.mode.lock().unwrap() = "hour".into();
        assert_eq!(
            f.broker.sudo(sudo()).await.err(),
            Some(nothing(Program::Sudo, NothingGiven::AnswerInvalid))
        );
    }

    #[tokio::test]
    async fn sudo_rechecks_again_at_askpass_after_an_approved_spawn() {
        let f = fixture();
        deposit_sudo(&f);
        let mut approved = f.broker.sudo(sudo()).await.unwrap();
        let spawned = AtomicBool::new(false);
        approved
            .spawn_sudo(|| spawned.store(true, Ordering::SeqCst))
            .await
            .unwrap();
        assert!(spawned.load(Ordering::SeqCst));
        f.scope.revoke();
        assert_eq!(
            approved
                .deliver(|_| panic!("revoked password must not reach askpass"))
                .await
                .err(),
            Some(ended(Program::Sudo))
        );
    }

    #[tokio::test]
    async fn one_sudo_approval_cannot_spawn_twice_and_stop_blocks_delivery() {
        let f = fixture();
        deposit_sudo(&f);
        let mut approved = f.broker.sudo(sudo()).await.unwrap();
        approved.spawn_sudo(|| ()).await.unwrap();
        assert_eq!(
            approved
                .spawn_sudo(|| panic!("one approval cannot spawn a second sudo"))
                .await
                .err(),
            Some(nothing(Program::Sudo, NothingGiven::SudoNotStarted))
        );
        let approved = f.broker.ssh_sign(ssh()).await.unwrap();
        f.lost.send_replace(true);
        assert_eq!(
            approved
                .deliver(|_| panic!("stopped operation cannot deliver"))
                .await
                .err(),
            Some(nothing(Program::Ssh, NothingGiven::RouteLost))
        );
    }

    #[tokio::test]
    async fn cancelling_the_wait_or_dropping_an_outcome_withdraws_the_card() {
        let f = fixture();
        let approved = f.broker.ssh_sign(ssh()).await.unwrap();
        drop(approved);
        tokio::time::timeout(Duration::from_secs(2), async {
            // The record goes after the withdrawal has been answered.
            while f.cards.withdrawals.lock().unwrap().is_empty()
                || !cards::pending(&f.broker.db.lock().unwrap())
                    .unwrap()
                    .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        *f.cards.mode.lock().unwrap() = "hold".into();
        {
            let operation = f.broker.ssh_sign(ssh());
            tokio::pin!(operation);
            // Wait for the second card request, then drop its waiting future
            // without revoking the authorization scope.
            tokio::select! {
                biased;
                result = &mut operation => panic!("pending card unexpectedly ended: {:?}", result.err()),
                result = tokio::time::timeout(Duration::from_secs(2), async {
                    while f.cards.requests.lock().unwrap().len() < 2 { tokio::time::sleep(Duration::from_millis(5)).await; }
                }) => result.unwrap(),
            }
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while f.cards.withdrawals.lock().unwrap().len() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(cards::pending(&f.broker.db.lock().unwrap())
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn runtime_restart_withdraws_the_old_card_and_loses_its_waiter() {
        struct Transport(Arc<AtomicUsize>);
        impl crate::subc::ConsentTransport for Transport {
            fn call(&self, _: crate::subc::ConsentCall) -> crate::subc::ConsentFuture {
                self.0.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(json!({})) })
            }
        }
        let _serial = crate::secret::consent::TEST_TRANSPORT_LOCK.lock().unwrap();
        let mut f = fixture();
        *f.cards.mode.lock().unwrap() = "hold".into();
        let withdrawals = Arc::new(AtomicUsize::new(0));
        install_transport(Arc::new(Transport(withdrawals.clone())));
        let old_guard = runtime_guard();
        f.broker.lost = RUNTIME.lock().unwrap().as_ref().unwrap().lost.subscribe();
        let operation = f.broker.ssh_sign(ssh());
        let restart = async {
            tokio::time::timeout(Duration::from_secs(2), f.cards.reading.notified())
                .await
                .unwrap();
            install_transport(Arc::new(Transport(withdrawals.clone())));
            startup(f.broker.db.clone()).await.unwrap();
            drop(old_guard);
            assert!(
                !*RUNTIME.lock().unwrap().as_ref().unwrap().lost.borrow(),
                "old runtime guard must not stop the replacement"
            );
        };
        let (result, ()) = tokio::join!(operation, restart);
        assert_eq!(result.err(), Some(Refusal::SecretCardLost));
        // The new runtime's start and the request that lost its runtime both
        // withdraw the card; the one that comes second finds nothing left.
        assert!(
            withdrawals.load(Ordering::SeqCst) > 0
                || !f.cards.withdrawals.lock().unwrap().is_empty()
        );
        assert!(cards::pending(&f.broker.db.lock().unwrap())
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn stop_loses_pending_card_and_startup_withdraws_persisted_card() {
        let f = fixture();
        *f.cards.mode.lock().unwrap() = "hold".into();
        let operation = f.broker.ssh_sign(ssh());
        let stop = async {
            tokio::time::timeout(Duration::from_secs(2), f.cards.entered.notified())
                .await
                .expect("card must be filed before barrier");
            f.lost.send_replace(true);
        };
        let (result, ()) = tokio::join!(operation, stop);
        assert_eq!(result.err(), Some(Refusal::SecretCardLost));
        assert!(cards::pending(&f.broker.db.lock().unwrap())
            .unwrap()
            .is_empty());
        let pending = PendingCard {
            elicitation_id: "el_crashed".into(),
            scope: AuthorizationStamp::from(&f.broker.context.stamp),
            expires_at_ms: now_ms() + 600_000,
        };
        cards::record(&f.broker.db.lock().unwrap(), &pending).unwrap();
        let recovery = cards::withdraw_pending(&f.broker.db, now_ms(), |card| async move {
            assert_eq!(card.elicitation_id, "el_crashed");
            Withdrawal::Replied
        })
        .await
        .unwrap();
        assert_eq!(recovery.ended, 1);
        assert!(cards::pending(&f.broker.db.lock().unwrap())
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn display_fields_refuse_fact_line_spoofing_before_any_source_use() {
        for bad in ['\n', '\u{200e}', '\u{2028}', '\u{2029}'] {
            for field in [
                "workdir",
                "purpose",
                "host",
                "user",
                "file",
                "computer",
                "invoking_user",
                "target_user",
                "expects",
                "path",
            ] {
                let mut f = fixture();
                let injected = format!("safe{bad}Command: forged");
                let mut ssh = ssh();
                let mut sudo = sudo();
                let mut git = git();
                let mut passphrase = SshPassphraseRequest {
                    file: "/key".into(),
                    target: target(),
                };
                match field {
                    "workdir" => f.broker.context.workdir = format!("/{injected}"),
                    "purpose" => f.broker.context.purpose = injected,
                    "host" => ssh.target.host = injected,
                    "user" => ssh.target.user = injected,
                    "file" => passphrase.file = injected,
                    "computer" => sudo.computer = injected,
                    "invoking_user" => sudo.invoking_user = injected,
                    "target_user" => sudo.target_user = injected,
                    "expects" => sudo.expects = injected,
                    "path" => git.target.path = injected,
                    _ => unreachable!(),
                }
                let refused = match field {
                    "file" => f.broker.ssh_passphrase(passphrase).await.is_err(),
                    "computer" | "invoking_user" | "target_user" | "expects" => {
                        f.broker.sudo(sudo).await.is_err()
                    }
                    "path" => f.broker.git(git).await.is_err(),
                    _ => f.broker.ssh_sign(ssh).await.is_err(),
                };
                assert!(refused, "{field}: {bad:?}");
                assert!(f.cards.requests.lock().unwrap().is_empty());
                assert_eq!(f.sources.agent.load(Ordering::SeqCst), 0);
                assert_eq!(f.sources.helper.load(Ordering::SeqCst), 0);
            }
        }
        // Structured facts do not make embedded line separators harmless.
        let mut context = context();
        context.purpose = "Inspect\nAgent: someone else".into();
        assert!(encode_card(&context, Card::Ssh(&target()), None).is_err());
    }

    #[tokio::test]
    async fn display_validation_cannot_be_bypassed_by_a_rule_or_no_helper() {
        let mut f = fixture();
        rules::grant(
            &f.broker.db.lock().unwrap(),
            &AuthorizationStamp::from(&f.broker.context.stamp),
            &RuleKey::Ssh {
                user: "alice".into(),
                host: "example.test".into(),
                port: 22,
                public_key: b"public".to_vec(),
            },
            RuleDuration::Session,
            now_ms(),
        )
        .unwrap();
        f.broker.context.workdir = "/work\u{2028}Command: forged".into();
        assert!(f.broker.ssh_sign(ssh()).await.is_err());
        f.sources.configured.store(false, Ordering::SeqCst);
        assert!(f.broker.git(git()).await.is_err());
        assert_eq!(f.sources.agent.load(Ordering::SeqCst), 0);
        assert_eq!(f.sources.helper.load(Ordering::SeqCst), 0);
        assert!(f.cards.requests.lock().unwrap().is_empty());
    }

    #[test]
    fn card_display_byte_caps_and_facts_leave_the_asker_to_approvals() {
        for (field, limit) in [("workdir", 1024), ("purpose", 512)] {
            let mut context = context();
            let value = "x".repeat(limit + 1);
            match field {
                "workdir" => context.workdir = value,
                _ => context.purpose = value,
            }
            assert!(
                encode_card(&context, Card::Ssh(&target()), None).is_err(),
                "{field}"
            );
        }
        let context = context();
        let passphrase = SshPassphraseRequest {
            file: "/key".into(),
            target: target(),
        };
        for card in [Card::Ssh(&passphrase.target), Card::Passphrase(&passphrase)] {
            let encoded = encode_card(&context, card, None).unwrap();
            // Approvals names the asker from the scope stamp, so AFT sends no
            // row for it.
            assert!(encoded["facts"].as_array().unwrap().iter().all(|fact| {
                !matches!(fact["label"].as_str(), Some("Fonso" | "The Fonso says"))
                    && fact["value"] != context.session
                    && fact["value"] != context.purpose
            }));
        }
        let sudo = encode_card(&context, Card::Sudo(&sudo()), None).unwrap();
        assert!(sudo["facts"]
            .as_array()
            .unwrap()
            .contains(&json!({"label":"The Fonso says","value":context.purpose})));
    }

    #[tokio::test]
    async fn matched_hour_rule_expires_before_delivery_or_signer_completion() {
        for during_sign in [false, true] {
            let f = fixture();
            let clock = Arc::new(AtomicI64::new(10_000));
            TEST_CLOCK
                .scope(clock.clone(), async {
                    rules::grant(
                        &**f.broker.db.lock().unwrap(),
                        &AuthorizationStamp::from(&f.broker.context.stamp),
                        &RuleKey::Ssh {
                            user: "alice".into(),
                            host: "example.test".into(),
                            port: 22,
                            public_key: b"public".to_vec(),
                        },
                        RuleDuration::Hour,
                        10_000,
                    )
                    .unwrap();
                    if during_sign {
                        *f.sources.clock_jump.lock().unwrap() = Some((clock.clone(), 3_610_000));
                    }
                    let approved = f.broker.ssh_sign(ssh()).await.unwrap();
                    clock.store(3_610_000, Ordering::SeqCst);
                    assert_eq!(
                        approved
                            .deliver(|_| panic!("expired material delivered"))
                            .await,
                        Err(nothing(Program::Ssh, NothingGiven::ApprovalRanOut))
                    );
                    assert!(f.cards.requests.lock().unwrap().is_empty());
                })
                .await;
        }
    }

    #[tokio::test]
    async fn revocation_waits_for_inflight_delivery_and_spawn() {
        for spawn in [false, true] {
            let f = fixture();
            let program = if spawn { Program::Sudo } else { Program::Ssh };
            let without_card = || f.broker.approved((), program, None, CardLog::default());
            let mut approved = without_card().await.unwrap();
            let next = without_card().await.unwrap();
            let start = Arc::new(std::sync::Barrier::new(2));
            let revoker_start = start.clone();
            let authorization = f.scope.clone();
            let (attempted, attempt) = std::sync::mpsc::channel();
            let (finished, finish) = std::sync::mpsc::channel();
            let revoker = std::thread::spawn(move || {
                revoker_start.wait();
                let blocked = authorization.write_blocked_for_test();
                attempted.send(blocked).unwrap();
                authorization.revoke();
                finished.send(()).unwrap();
            });
            let handoff = || {
                start.wait();
                assert!(
                    attempt.recv().unwrap(),
                    "revocation passed an in-flight handoff"
                );
                assert!(finish.try_recv().is_err());
            };
            if spawn {
                approved.spawn_sudo(handoff).await.unwrap();
            } else {
                approved.deliver(|_| handoff()).await.unwrap();
            }
            revoker.join().unwrap();
            assert_eq!(
                next.deliver(|_| panic!("delivery after revocation")).await,
                Err(ended(program))
            );
        }
    }

    #[tokio::test]
    async fn cancelled_mid_filing_is_recorded_then_withdrawn_by_its_owner() {
        let f = fixture();
        *f.cards.mode.lock().unwrap() = "filing-hold".into();
        let dropped = Arc::new(AtomicBool::new(false));
        let mut key = super::super::sealed_text::fixtures::fixture_key(4096);
        key.observe_drop(dropped.clone());
        let params = encode_card(&f.broker.context, Card::Sudo(&sudo()), Some(&key)).unwrap();
        let mut call = Box::pin(
            f.broker
                .card(params, Some(key), Program::Sudo, None, None, None),
        );
        tokio::select! { _ = f.cards.entered.notified() => {}, _ = &mut call => panic!("filing did not pause") }
        assert!(cards::pending(&f.broker.db.lock().unwrap())
            .unwrap()
            .is_empty());
        drop(call);
        f.cards.release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), f.cards.withdrawn.notified())
            .await
            .unwrap();
        assert_eq!(f.cards.withdrawals.lock().unwrap().len(), 1);
        // The filing task removes the saved card on a blocking thread, right
        // after it has the withdrawal's reply.
        tokio::time::timeout(Duration::from_secs(2), async {
            while cards::has_pending(&f.broker.db.lock().unwrap()).unwrap() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the withdrawn card stayed saved");
        assert_eq!(f.sources.agent.load(Ordering::SeqCst), 0);
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn declined_card_key_drops_before_a_blocked_withdrawal() {
        let f = fixture();
        *f.cards.mode.lock().unwrap() = "decline-withdraw-hold".into();
        let dropped = Arc::new(AtomicBool::new(false));
        let mut key = super::super::sealed_text::fixtures::fixture_key(4096);
        key.observe_drop(dropped.clone());
        let params = encode_card(&f.broker.context, Card::Sudo(&sudo()), Some(&key)).unwrap();
        let operation = f
            .broker
            .card(params, Some(key), Program::Sudo, None, None, None);
        let observe = async {
            f.cards.withdrawal_entered.notified().await;
            assert!(dropped.load(Ordering::SeqCst));
            f.cards.withdrawal_release.notify_one();
        };
        let (result, ()) = tokio::join!(operation, observe);
        assert_eq!(result.err(), Some(declined(Program::Sudo)));
    }

    #[tokio::test]
    async fn returned_filing_id_is_withdrawn_if_durable_recording_fails() {
        let f = fixture();
        *f.cards.mode.lock().unwrap() = "filing-hold".into();
        let dropped = Arc::new(AtomicBool::new(false));
        let mut key = super::super::sealed_text::fixtures::fixture_key(4096);
        key.observe_drop(dropped.clone());
        let params = encode_card(&f.broker.context, Card::Sudo(&sudo()), Some(&key)).unwrap();
        let operation = f
            .broker
            .card(params, Some(key), Program::Sudo, None, None, None);
        let fail_recording = async {
            f.cards.entered.notified().await;
            f.broker
                .db
                .lock()
                .unwrap()
                .execute("DROP TABLE local_secret_pending_cards", [])
                .unwrap();
            f.cards.release.notify_one();
        };
        let (result, ()) = tokio::join!(operation, fail_recording);
        assert_eq!(
            result.err(),
            Some(nothing(Program::Sudo, NothingGiven::ApprovalNotSaved))
        );
        tokio::time::timeout(Duration::from_secs(2), f.cards.withdrawn.notified())
            .await
            .unwrap();
        assert!(dropped.load(Ordering::SeqCst));
        assert_eq!(f.cards.withdrawals.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn expired_rule_also_refuses_spawn_and_destroys_its_value() {
        let f = fixture();
        let mut approved = f
            .broker
            .approved((), Program::Sudo, None, CardLog::default())
            .await
            .unwrap();
        approved.set_rule(Some(rules::RuleLease {
            scope: AuthorizationStamp::from(&f.broker.context.stamp),
            expires_at_ms: Some(10),
        }));
        TEST_CLOCK
            .scope(Arc::new(AtomicI64::new(10)), async {
                assert_eq!(
                    approved.spawn_sudo(|| panic!("expired spawn")).await,
                    Err(nothing(Program::Sudo, NothingGiven::ApprovalRanOut))
                );
                assert!(approved.test_state().0.is_none());
                assert_eq!(
                    approved
                        .spawn_sudo(|| panic!("reused expired approval"))
                        .await,
                    Err(nothing(Program::Sudo, NothingGiven::SudoNotStarted))
                );
            })
            .await;
    }

    #[tokio::test]
    async fn lost_filing_reply_and_unrecorded_answer_cannot_authorize_delivery() {
        let f = fixture();
        *f.cards.mode.lock().unwrap() = "lost-reply".into();
        assert_eq!(f.broker.ssh_sign(ssh()).await.err(), Some(unavailable()));
        assert_eq!(
            f.cards.requests.lock().unwrap()[0]["expires_in_ms"],
            600_000
        );
        assert!(cards::pending(&f.broker.db.lock().unwrap())
            .unwrap()
            .is_empty());
        // Answering the orphan is observable at Cingulate, but no broker is
        // waiting for this id and no new operation adopts that answer.
        *f.cards.mode.lock().unwrap() = "hour".into();
        let answer = f.cards.read("el_1", true).await.unwrap();
        assert_eq!(answer["answered_choice_id"], "hour");
        assert_eq!(f.sources.agent.load(Ordering::SeqCst), 0);
        let count: i64 = f
            .broker
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM local_secret_source_a_rules",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn rejected_values_drop_before_blocked_withdrawal_and_spawn_is_terminal() {
        struct Probe(Arc<AtomicBool>);
        impl Drop for Probe {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        for spawn in [false, true] {
            let f = fixture();
            let dropped = Arc::new(AtomicBool::new(false));
            let card = PendingCard {
                elicitation_id: "el_probe".into(),
                scope: AuthorizationStamp::from(&f.broker.context.stamp),
                expires_at_ms: now_ms() + 600_000,
            };
            cards::record(&f.broker.db.lock().unwrap(), &card).unwrap();
            let mut approved = f
                .broker
                .approved(
                    Probe(dropped.clone()),
                    Program::Sudo,
                    Some(HeldCard {
                        sudo_queue: None,
                        pending: card,
                        vault: None,
                        recorded: true,
                    }),
                    CardLog::default(),
                )
                .await
                .unwrap();
            f.scope.revoke();
            *f.cards.mode.lock().unwrap() = "withdraw-hold".into();
            let reject = async {
                if spawn {
                    approved.spawn_sudo(|| panic!("revoked spawn")).await
                } else {
                    approved.deliver(|_| panic!("revoked delivery")).await
                }
            };
            let observe = async {
                f.cards.withdrawal_entered.notified().await;
                assert!(dropped.load(Ordering::SeqCst));
                f.cards.withdrawal_release.notify_one();
            };
            let (result, ()) = tokio::join!(reject, observe);
            assert_eq!(result, Err(ended(Program::Sudo)));
        }
    }

    #[tokio::test]
    async fn disabled_vault_uses_shared_feature_off_outcome_without_fallback() {
        struct Disabled;
        impl SecretUseTransport for Disabled {
            fn secret_local_use(
                &self,
                request: &crate::local_secret::statement::Request,
            ) -> std::result::Result<zeroize::Zeroizing<Vec<u8>>, String> {
                if request.is_ssh_sign() {
                    self.secret_ssh_sign(request.to_params())
                } else {
                    self.secret_use(request.to_params())
                }
            }
            fn secret_use(&self, _: Value) -> std::result::Result<Zeroizing<Vec<u8>>, String> {
                Ok(Zeroizing::new(
                    br#"{"error":{"code":"secret_local_programs_disabled","class":"permanent"}}"#
                        .to_vec(),
                ))
            }
            fn secret_ssh_sign(
                &self,
                params: Value,
            ) -> std::result::Result<Zeroizing<Vec<u8>>, String> {
                self.secret_use(params)
            }
        }
        let mut f = fixture();
        f.broker.vault = Arc::new(Disabled);
        assert_eq!(
            f.broker.sudo(sudo()).await.err(),
            Some(Refusal::SecretVaultFeatureOff {
                program: Program::Sudo
            })
        );
        let mut request = ssh();
        request.source = SshKey::Vault {
            credential_id: "signing:fake-key".into(),
        };
        assert_eq!(
            f.broker.ssh_sign(request).await.err(),
            Some(Refusal::SecretVaultFeatureOff {
                program: Program::Ssh
            })
        );
        assert!(f.cards.requests.lock().unwrap().is_empty());
        assert_eq!(f.sources.agent.load(Ordering::SeqCst), 0);
    }

    struct ScriptedTransport {
        answers: Mutex<
            std::collections::VecDeque<std::result::Result<Value, crate::subc::ConsentError>>,
        >,
        calls: AtomicUsize,
    }
    impl crate::subc::ConsentTransport for ScriptedTransport {
        fn call(&self, _: crate::subc::ConsentCall) -> crate::subc::ConsentFuture {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let answer = self
                .answers
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected consent call");
            Box::pin(async move { answer })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn startup_scope_gone_cleans_recorded_card_without_blocking_readiness() {
        let _serial = crate::secret::consent::TEST_TRANSPORT_LOCK.lock().unwrap();
        let f = fixture();
        cards::record(
            &f.broker.db.lock().unwrap(),
            &PendingCard {
                elicitation_id: "el_old".into(),
                scope: AuthorizationStamp::from(&f.broker.context.stamp),
                expires_at_ms: now_ms() + 600_000,
            },
        )
        .unwrap();
        let transport = Arc::new(ScriptedTransport {
            answers: Mutex::new([Err(crate::subc::ConsentError::ScopeGone("ended".into()))].into()),
            calls: AtomicUsize::new(0),
        });
        install_transport(transport.clone());
        tokio::time::timeout(Duration::from_millis(100), startup(f.broker.db.clone()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        assert!(cards::pending(&f.broker.db.lock().unwrap())
            .unwrap()
            .is_empty());
        assert!(*RUNTIME.lock().unwrap().as_ref().unwrap().ready.borrow());
    }

    #[tokio::test]
    async fn transient_consent_read_does_not_mark_the_runtime_lost() {
        let context = context();
        let transport = Arc::new(ScriptedTransport {
            answers: Mutex::new(
                [
                    Err(crate::subc::ConsentError::Unavailable("temporary".into())),
                    Ok(json!({"kind":"consent","state":"pending"})),
                ]
                .into(),
            ),
            calls: AtomicUsize::new(0),
        });
        let (lost, receiver) = tokio::sync::watch::channel(false);
        let adapter = ProductionConsent {
            runtime: tokio::runtime::Handle::current(),
            typed: crate::subc::SealedTextConsent::with_test_transport(
                crate::subc::SealedTextConsentContext {
                    scope: SecretScope::from_stamp(&context.stamp),
                    project_root: context.project_root.clone(),
                    session: context.session.clone(),
                },
                transport.clone(),
            ),
            transport,
            context,
            ready: tokio::sync::watch::channel(true).1,
            lost,
        };
        assert_eq!(adapter.read("el_1", true).await, Err(unavailable()));
        assert!(!*receiver.borrow());
        assert_eq!(
            adapter.read("el_1", true).await.unwrap()["state"],
            "pending"
        );
        assert!(!*receiver.borrow());
    }

    #[tokio::test]
    async fn stopped_git_task_withdraws_its_own_sign_in_card_with_a_reason() {
        struct Approvals(Mutex<Vec<Value>>);
        impl crate::subc::ConsentTransport for Approvals {
            fn supports_person_stopped(&self, _: Duration) -> crate::subc::CapabilityFuture {
                Box::pin(async { true })
            }

            fn call(&self, call: crate::subc::ConsentCall) -> crate::subc::ConsentFuture {
                assert_eq!(call.method, "consent.withdraw");
                self.0.lock().unwrap().push(call.params);
                Box::pin(async { Ok(json!({"state":"withdrawn"})) })
            }
        }

        let transport = Arc::new(Approvals(Mutex::default()));
        let mut context = context();
        let waits = aft_net::local_secret::approval_wait::ApprovalWaits::default();
        context.approval_waits = Some(waits.clone());
        let adapter = ProductionConsent {
            runtime: tokio::runtime::Handle::current(),
            typed: crate::subc::SealedTextConsent::with_test_transport(
                crate::subc::SealedTextConsentContext {
                    scope: SecretScope::from_stamp(&context.stamp),
                    project_root: context.project_root.clone(),
                    session: context.session.clone(),
                },
                transport.clone(),
            ),
            transport: transport.clone(),
            context,
            ready: tokio::sync::watch::channel(true).1,
            lost: tokio::sync::watch::channel(false).0,
        };
        let card = HeldCard {
            pending: PendingCard {
                elicitation_id: "el_git".into(),
                scope: AuthorizationStamp::from(&adapter.context.stamp),
                expires_at_ms: now_ms() + 600_000,
            },
            recorded: true,
            vault: None,
            sudo_queue: None,
        };
        waits.note_person_stop();
        assert_eq!(card.withdraw(&adapter).await, Withdrawal::Replied);
        assert_eq!(
            *transport.0.lock().unwrap(),
            [json!({"elicitation_id":"el_git", "reason":"person_stopped"})]
        );
    }

    #[test]
    fn cingulate_tagged_filing_requests_pass_the_fake_validator() {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        let typed: Value = serde_json::from_str(include_str!(
            "../../../aft/tests/fixtures/cingulate_consent_v1_1/sealed-text-filing-request.json"
        ))
        .unwrap();
        validate_filed_card(&typed["params"]).unwrap();
        let vectors: Value = serde_json::from_str(include_str!(
            "../../../aft/tests/fixtures/secret_local_use_vectors_v1_2/vectors.json"
        ))
        .unwrap();
        let cases = vectors["cases"].as_array().unwrap();
        assert!(!cases.is_empty());
        for case in cases {
            let approval = &case["approval_required"]["json"];
            let expected = json!({"kind":"secret_use","secret_use":{"items":[{
                "request_id":approval["request_id"],
                "statement_b64url":approval["statement_b64url"],
            }]}});
            let encoded = vault_card(
                &context(),
                &ApprovalRequest {
                    request_id: approval["request_id"].as_str().unwrap().into(),
                    statement_b64url: approval["statement_b64url"].as_str().unwrap().into(),
                    expires_at_ms: approval["expires_at_ms"].as_u64().unwrap(),
                },
            );
            assert_eq!(
                serde_json::to_vec(&encoded).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
            validate_filed_card(&encoded)
                .unwrap_or_else(|error| panic!("{}: {error}", case["case"]));
            let mut statement: Value = serde_json::from_slice(
                &URL_SAFE_NO_PAD
                    .decode(approval["statement_b64url"].as_str().unwrap())
                    .unwrap(),
            )
            .unwrap();
            if statement["program"] == "ssh" {
                assert!(statement.get("purpose").is_none());
                for purpose in [json!("administer server"), json!(""), Value::Null] {
                    let mut with_purpose = statement.clone();
                    with_purpose["purpose"] = purpose;
                    let mut malformed = encoded.clone();
                    malformed["secret_use"]["items"][0]["statement_b64url"] =
                        json!(URL_SAFE_NO_PAD
                            .encode(crate::feature_config::canonical_json(&with_purpose)));
                    assert!(
                        validate_filed_card(&malformed).is_err(),
                        "ssh purpose accepted"
                    );
                }
            }
            let mut malformed = encoded;
            statement["use"] = json!({"sudo":null});
            malformed["secret_use"]["items"][0]["statement_b64url"] =
                json!(URL_SAFE_NO_PAD.encode(crate::feature_config::canonical_json(&statement)));
            assert!(
                validate_filed_card(&malformed).is_err(),
                "object-form local use accepted"
            );
        }
    }

    #[tokio::test]
    async fn fake_transport_refuses_legacy_cards_and_invalid_cingulate_members() {
        let valid = encode_card(&context(), Card::Ssh(&target()), None).unwrap();
        validate_filed_card(&valid).unwrap();
        let mut invalid = Vec::new();
        for field in ["body", "choices"] {
            let mut card = valid.clone();
            card[field] = json!([]);
            invalid.push(card);
        }
        for field in [
            "prompt",
            "options",
            "default",
            "urgency",
            "on_expiry",
            "material_damage",
            "late_execution",
            "target",
        ] {
            let mut card = valid.clone();
            card.as_object_mut().unwrap().remove(field);
            invalid.push(card);
        }
        let mut no_effect = valid.clone();
        no_effect["options"][0]
            .as_object_mut()
            .unwrap()
            .remove("effect");
        invalid.push(no_effect);
        for (pointer, value) in [
            ("/default", json!("missing")),
            ("/default", json!("once")),
            ("/on_expiry", json!("allow")),
            ("/urgency", json!("urgent")),
            ("/late_execution", json!("later")),
            ("/expires_in_ms", json!(0)),
            ("/expires_in_ms", json!(86_400_001)),
            ("/options/0/id", json!("x".repeat(65))),
            ("/options/0/label", json!("x".repeat(201))),
            ("/options/0/id", json!("decline")),
            ("/options/0/label", json!("Allow\nnow")),
            ("/target/kind", json!("")),
            ("/scope", Value::Null),
        ] {
            let mut card = valid.clone();
            *card.pointer_mut(pointer).unwrap() = value;
            invalid.push(card);
        }
        let mut bad_group = valid.clone();
        bad_group["options"][0]["group"] = json!("ordinary");
        invalid.push(bad_group);
        for pointer in ["/options/0", "/target", "/facts/0"] {
            let mut card = valid.clone();
            card.pointer_mut(pointer)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("unknown".into(), json!(true));
            invalid.push(card);
        }
        let f = fixture();
        for card in invalid {
            assert!(validate_filed_card(&card).is_err(), "accepted {card}");
            assert_eq!(f.cards.request(card, None).await, Err(unavailable()));
        }
        assert!(f.cards.requests.lock().unwrap().is_empty());
    }

    #[test]
    fn local_secret_cards_never_call_the_fonso_an_agent() {
        assert!(says_agent("The agent's login") && says_agent("Agents"));
        assert!(!says_agent("ssh-agent agent_id fake-agent"));
        assert!(!says_agent("The Agent Foundational Toolkit"));
        let mut context = context();
        let sudo = sudo();
        let passphrase = SshPassphraseRequest {
            file: "/key".into(),
            target: target(),
        };
        let mut push = git();
        push.operation = GitOperation::Push;
        let mut fetch = git();
        fetch.operation = GitOperation::Fetch;
        let key = SealedText::new("password", "Password for alice", 1022).unwrap();
        for kind in ["head", "worker"] {
            context.stamp.kind = serde_json::from_value(json!(kind)).unwrap();
            for card in [
                Card::Sudo(&sudo),
                Card::Ssh(&passphrase.target),
                Card::Passphrase(&passphrase),
                Card::Git(&push),
                Card::Git(&fetch),
            ] {
                for key in [None, Some(&key)] {
                    let encoded = encode_card(&context, card, key).unwrap();
                    let mut texts = vec![&encoded["title"], &encoded["prompt"]];
                    texts.push(&encoded["target"]["label"]);
                    for fact in encoded["facts"].as_array().unwrap() {
                        texts.extend([&fact["label"], &fact["value"]]);
                    }
                    for option in encoded["options"].as_array().unwrap() {
                        texts.push(&option["label"]);
                    }
                    if key.is_some() {
                        texts.push(&encoded["inputs"][0]["label"]);
                    }
                    for text in texts {
                        let text = text.as_str().unwrap();
                        assert!(!says_agent(text), "{kind} card says {text:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn card_samples_match_production_encoder() {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        use sha2::{Digest, Sha256};
        let mut context = context();
        context.argv = vec![
            "/usr/bin/sudo".into(),
            "-S".into(),
            "-k".into(),
            "--".into(),
            "id".into(),
        ];
        let request = sudo();
        let key = super::super::sealed_text::fixtures::fixture_key_for(
            "password",
            "Password for alice on fake-computer",
            1022,
        );
        let mut cases = vec![(
            "sudo-typed",
            encode_card(&context, Card::Sudo(&request), Some(&key)).unwrap(),
            "send (once), decline",
        )];
        let vectors_bytes = include_bytes!(
            "../../../aft/tests/fixtures/secret_local_use_vectors_v1_2/vectors.json"
        );
        assert_eq!(
            format!("{:x}", Sha256::digest(vectors_bytes)),
            "02b6c9a5cff3f67434e9d74a6d510ca9ee81c7118002b3767dfe6250359f1e18"
        );
        let vectors: Value = serde_json::from_slice(vectors_bytes).unwrap();
        let vault_sample = |context: &Context, case_name: &str| {
            let case = vectors["cases"]
                .as_array()
                .unwrap()
                .iter()
                .find(|case| case["case"] == case_name)
                .unwrap();
            let approval = &case["approval_required"]["json"];
            let statement_b64url = approval["statement_b64url"].as_str().unwrap();
            assert_eq!(statement_b64url, case["statement"]["b64url"]);
            assert_eq!(
                format!(
                    "{:x}",
                    Sha256::digest(URL_SAFE_NO_PAD.decode(statement_b64url).unwrap())
                ),
                case["statement"]["sha256"]
            );
            // Preserve the vault's published statement bytes; rewriting even its expiry
            // would change the statement digest bound by the phone's approval.
            vault_card(
                context,
                &ApprovalRequest {
                    request_id: approval["request_id"].as_str().unwrap().into(),
                    statement_b64url: statement_b64url.into(),
                    expires_at_ms: approval["expires_at_ms"].as_u64().unwrap(),
                },
            )
        };
        cases.push((
            "sudo-vault",
            vault_sample(&context, "sudo_password-local"),
            "once, decline (vault statement)",
        ));
        context.argv = vec!["ssh".into(), "alice@example.test".into()];
        cases.push((
            "ssh-agent",
            encode_card(&context, Card::Ssh(&target()), None).unwrap(),
            "once, hour, session, decline",
        ));
        cases.push((
            "ssh-vault",
            vault_sample(&context, "ssh_sign-local"),
            "once, hour, session, decline (vault statement)",
        ));
        let request = SshPassphraseRequest {
            file: "/home/alice/.ssh/fake_ed25519".into(),
            target: target(),
        };
        let key = super::super::sealed_text::fixtures::fixture_key_for(
            "passphrase",
            "Password of the SSH key /home/alice/.ssh/fake_ed25519",
            4096,
        );
        cases.push((
            "ssh-passphrase",
            encode_card(&context, Card::Passphrase(&request), Some(&key)).unwrap(),
            "send (once), decline",
        ));
        for (name, operation, verb) in [
            ("git-push", GitOperation::Push, "push"),
            ("git-fetch", GitOperation::Fetch, "fetch"),
        ] {
            context.argv = vec![
                "git-remote-https".into(),
                "origin".into(),
                "https://example.test/org/repo.git".into(),
            ];
            context.purpose = format!("{verb} the fake repository");
            let mut request = git();
            request.operation = operation;
            cases.push((
                name,
                encode_card(&context, Card::Git(&request), None).unwrap(),
                "once, hour, session, decline",
            ));
        }
        let update = std::env::var_os("AFT_UPDATE_LOCAL_SECRET_CARDS").is_some();
        let root = if update {
            std::env::var_os("AFT_LOCAL_SECRET_CARDS_OUTPUT_DIR").map(PathBuf::from)
        } else {
            None
        }
        .unwrap_or_else(|| {
            crate::test_support::manifest_dir().join("../../test-vectors/local-secret-cards-v1.4")
        });
        if update {
            std::fs::create_dir_all(&root).unwrap();
        }
        let mut sums = String::new();
        let mut readme = String::from(concat!(
            "# Local secret approval cards v1.4\n\n",
            "The production AFT encoder generates these synthetic `consent.request` params.\n",
            "Ordinary cards include both the revised English and the matching `words` for\n",
            "peers that support `card-words/v1`. The typed input public key is the fake\n",
            "recipient from sealed-text-v1.1. No sample uses live credentials.\n\n",
            "Compared with v1.3, the ordinary cards change only displayed text and add\n",
            "`words`; option IDs, authority, targets, and untrusted facts are unchanged.\n",
            "The two vault cards remain byte-for-byte identical, including the request IDs\n",
            "and statements for `sudo_password-local` and `ssh_sign-local` from\n",
            "[Claustrum's vault vectors](../../crates/aft/tests/fixtures/secret_local_use_vectors_v1_2/vectors.json).\n\n",
            "| Case | Choices |\n|---|---|\n",
        ));
        for (name, params, choices) in cases {
            if name.ends_with("-vault") {
                assert!(params.get("words").is_none());
            } else {
                crate::subc::card_words::tests::check_consent(&params);
            }
            validate_filed_card(&params).unwrap_or_else(|error| panic!("{name}: {error}"));
            let bytes = format!("{}\n", serde_json::to_string_pretty(&params).unwrap());
            let previous = std::fs::read_to_string(
                crate::test_support::manifest_dir()
                    .join("../../test-vectors/local-secret-cards-v1.3")
                    .join(format!("{name}.json")),
            )
            .unwrap();
            if name.ends_with("-vault") {
                assert_eq!(bytes, previous, "{name}");
            } else {
                check_v13_card_fields(name, params, serde_json::from_str(&previous).unwrap());
            }
            sums.push_str(&format!(
                "{:x}  {name}.json\n",
                Sha256::digest(bytes.as_bytes())
            ));
            readme.push_str(&format!("| `{name}.json` | {choices} |\n"));
            check_sample(&root.join(format!("{name}.json")), &bytes, update);
        }
        readme.push_str("\nCheck (default, fails on drift):\n`cargo test -p aft-subc --lib -- local_secret::approval::tests::card_samples_match_production_encoder`\n\nRegenerate intentionally: prefix that command with `AFT_UPDATE_LOCAL_SECRET_CARDS=1`.\nTo generate outside the source tree, also set `AFT_LOCAL_SECRET_CARDS_OUTPUT_DIR=<directory>`.\nThe SHA256SUMS file covers the request JSON files, in the table order.\n");
        check_sample(&root.join("SHA256SUMS"), &sums, update);
        check_sample(&root.join("README.md"), &readme, update);
    }

    // Replace only the fields whose English changed before comparing with the
    // old filing. The request authority and the Fonso's own words must match.
    fn check_v13_card_fields(name: &str, mut card: Value, previous: Value) {
        let words = card.as_object_mut().unwrap().remove("words").unwrap();
        assert_eq!(words["target"]["label"], "as_written");
        for (fact, words) in card["facts"]
            .as_array()
            .unwrap()
            .iter()
            .zip(words["facts"].as_array().unwrap())
        {
            if matches!(
                fact["label"].as_str().unwrap(),
                "Command" | "Folder" | "The Fonso says" | "What the Fonso expects to happen"
            ) {
                assert_eq!(words["value"], "as_written");
            }
        }
        card["title"] = previous["title"].clone();
        card["prompt"] = previous["prompt"].clone();
        match name {
            "sudo-typed" => {
                card["facts"][3]["label"] = previous["facts"][3]["label"].clone();
                card["facts"][4] = previous["facts"][4].clone();
            }
            "ssh-passphrase" => card["inputs"][0]["label"] = previous["inputs"][0]["label"].clone(),
            "ssh-agent" | "git-push" | "git-fetch" => {
                assert_eq!(card["options"][1]["label"], "Allow for an hour");
                assert_eq!(
                    words["options"]["hour"]["label"],
                    json!({"code":"local_secret_allow_hour"})
                );
                assert_eq!(card["options"][2]["label"], "Allow until this chat ends");
                if name == "ssh-agent" {
                    card["facts"][0]["label"] = previous["facts"][0]["label"].clone();
                }
                card["facts"][0]["value"] = previous["facts"][0]["value"].clone();
                for i in [1, 2] {
                    card["options"][i]["label"] = previous["options"][i]["label"].clone();
                }
            }
            _ => panic!("unexpected card: {name}"),
        }
        assert_eq!(card, previous, "{name} must otherwise match v1.3");
    }

    #[test]
    fn card_words_local_secret_lists_all_sudo_undo_answers() {
        let mut request = sudo();
        for (undoable, answer) in [
            (Undoable::Yes, "Yes"),
            (Undoable::No, "No"),
            (Undoable::Unknown, "The Fonso doesn't know"),
        ] {
            request.undoable = undoable;
            let key =
                SealedText::new("password", "Password for alice on fake-computer", 1022).unwrap();
            let encoded = encode_card(&context(), Card::Sudo(&request), Some(&key)).unwrap();
            assert_eq!(
                encoded["facts"][4],
                json!({
                    "label":"Can it be undone, according to the Fonso?",
                    "value":answer,
                })
            );
            crate::subc::card_words::tests::check_consent(&encoded);
        }
    }

    #[test]
    fn card_words_local_secret_displays_native_key_path() {
        let original = r"C:\Users\Jörg Müller\.ssh/id_pass";
        let request = SshPassphraseRequest {
            file: original.into(),
            target: target(),
        };
        let label = card_text::passphrase_label(&request.file);
        let key = SealedText::new("passphrase", &label.english, 4096).unwrap();
        let params = encode_card(&context(), Card::Passphrase(&request), Some(&key)).unwrap();
        let displayed = if cfg!(windows) {
            r"C:\Users\Jörg Müller\.ssh\id_pass"
        } else {
            original
        };
        assert!(params["title"].as_str().unwrap().contains(displayed));
        assert_eq!(
            params["inputs"][0]["label"],
            format!("Password of the SSH key {displayed}")
        );
        assert_eq!(request.file, original);
    }

    #[test]
    fn card_words_local_secret_omits_all_words_for_an_unrepresentable_file_name() {
        let request = SshPassphraseRequest {
            file: format!("/{}", "x".repeat(400)),
            target: target(),
        };
        let label = card_text::passphrase_label(&request.file);
        let key = SealedText::new("passphrase", &label.english, 4096).unwrap();
        let params = encode_card(&context(), Card::Passphrase(&request), Some(&key)).unwrap();
        assert!(params.get("words").is_none());
        assert_eq!(
            params["inputs"][0]["label"],
            format!("Password of the SSH key {}", request.file)
        );
    }

    fn check_sample(path: &std::path::Path, content: &str, update: bool) {
        if update {
            std::fs::write(path, content).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(path).unwrap_or_default(),
            content,
            "card sample drift at {}",
            path.display()
        );
    }
}

/// Why the card wasn't filed. The caller puts the real program in.
fn typed_error(error: crate::subc::SealedTextConsentError) -> Refusal<'static> {
    match error {
        crate::subc::SealedTextConsentError::ScopeGone => {
            nothing(Program::Ssh, NothingGiven::AskerEnded)
        }
        crate::subc::SealedTextConsentError::Codec(error) => codec_error(error),
        _ => unavailable(),
    }
}

/// Why AFT didn't get the answer of a filed card. The caller puts the real
/// program in.
fn read_error(error: crate::subc::SealedTextConsentError) -> Refusal<'static> {
    use crate::subc::SealedTextConsentError as ReadError;
    let reason = match error {
        ReadError::Unavailable => return unavailable(),
        ReadError::Refused { code } if code == "cancelled" => return unavailable(),
        ReadError::ScopeGone => NothingGiven::AskerEnded,
        ReadError::NotReleased(_) => NothingGiven::AnswerNotDeleted,
        ReadError::Refused { .. } | ReadError::Codec(_) | ReadError::InvalidReply => {
            NothingGiven::CardUnreadable
        }
    };
    nothing(Program::Ssh, reason)
}

impl Consent for ProductionConsent {
    fn runtime(&self) -> Option<tokio::runtime::Handle> {
        Some(self.runtime.clone())
    }

    fn ready(&self) -> ApprovalFuture<'_, ()> {
        Box::pin(async move {
            let mut ready = self.ready.clone();
            tokio::time::timeout(Duration::from_secs(10), async {
                while !*ready.borrow() {
                    ready.changed().await.map_err(|_| unavailable())?;
                }
                Ok(())
            })
            .await
            .map_err(|_| unavailable())??;
            if *self.lost.borrow() {
                return Err(Refusal::SecretCardLost);
            }
            Ok(())
        })
    }

    fn request<'a>(
        &'a self,
        mut params: Value,
        key: Option<&'a SealedText>,
    ) -> ApprovalFuture<'a, String> {
        Box::pin(async move {
            self.ready().await?;
            if let Some(key) = key {
                params
                    .as_object_mut()
                    .ok_or_else(unavailable)?
                    .remove("inputs");
                return self.typed.request(params, key).await.map_err(typed_error);
            }
            let stamp = AuthorizationStamp::from(&self.context.stamp);
            let reply = raw_call(
                &self.transport,
                stamp.selector(),
                self.context.project_root.clone(),
                self.context.session.clone(),
                "consent.request",
                params,
            )
            .await
            .map_err(|error| match error {
                crate::subc::ConsentError::ScopeGone(_) => {
                    nothing(Program::Ssh, NothingGiven::AskerEnded)
                }
                _ => unavailable(),
            })?;
            let id = reply
                .as_object()
                .filter(|object| object.len() == 1)
                .and_then(|object| object.get("elicitation_id"))
                .and_then(Value::as_str)
                .filter(|id| id.starts_with("el_") && id.len() > 3)
                .ok_or_else(unavailable)?;
            Ok(id.into())
        })
    }

    fn read<'a>(&'a self, id: &'a str, first: bool) -> ApprovalFuture<'a, Value> {
        Box::pin(async move {
            if first {
                self.typed.get(id).await
            } else {
                self.typed.await_answer(id, Duration::from_secs(1)).await
            }
            .map_err(read_error)
        })
    }

    fn hold_vault_card(&self, request: SecretConsentRequest) -> Option<CardHold> {
        CardHold::new(request)
    }

    fn withdraw<'a>(
        &'a self,
        card: &'a PendingCard,
    ) -> Pin<Box<dyn Future<Output = Withdrawal> + Send + 'a>> {
        Box::pin(async move {
            if self
                .context
                .approval_waits
                .as_ref()
                .is_some_and(|waits| waits.person_stopped())
            {
                self.typed.withdraw_person_stopped(card).await
            } else if card.scope == AuthorizationStamp::from(&self.context.stamp) {
                self.typed.withdraw(&card.elicitation_id).await
            } else {
                self.typed.withdraw_recorded(card).await
            }
        })
    }
}
