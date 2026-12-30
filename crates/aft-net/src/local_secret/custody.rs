//! Owns approved material until an authorized, synchronous handoff.

use super::authorization::Authorization;
use super::card_log::CardLog;
use super::refusal::{NothingGiven, Program, Refusal};
use super::{AuthorizationStamp, RuleLease};
use crate::secret::vault::Material;
use std::{future::Future, pin::Pin, sync::Arc};
use subc_protocol::scope::ScopeStamp;
use zeroize::Zeroizing;

pub type Result<T> = std::result::Result<T, Refusal<'static>>;
pub type ApprovalFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

pub struct Credential {
    pub username: Zeroizing<Vec<u8>>,
    pub password: Material,
}

/// A pending consent card owned by the daemon. The handoff knows how to end
/// it, not how or where it is filed.
pub trait PendingConsent: Send + Sync {
    fn settle(&self) -> Result<()>;
    fn withdraw(self: Box<Self>) -> Pin<Box<dyn Future<Output = ()> + Send>>;
    fn cancel_on_drop(self: Box<Self>);
}

/// Not cloneable and no material accessor: custody passes only through
/// `deliver`. Sudo must first use `spawn_sudo`, then deliver at its marker.
pub struct Approved<T> {
    value: Option<T>,
    deferred: Option<Box<dyn FnOnce() -> ApprovalFuture<'static, T> + Send>>,
    sudo_expires_at_ms: Option<i64>,
    stamp: ScopeStamp,
    authorization: Arc<Authorization>,
    program: Program,
    card: Option<Box<dyn PendingConsent>>,
    log: CardLog,
    lost: tokio::sync::watch::Receiver<bool>,
    now_ms: fn() -> i64,
    spawned: bool,
    rule: Option<RuleLease>,
    git_source: Option<super::operations::GitCredentialSource>,
}

impl<T> Approved<T> {
    pub fn new(
        value: T,
        sudo_expires_at_ms: Option<i64>,
        stamp: ScopeStamp,
        authorization: Arc<Authorization>,
        program: Program,
        card: Option<Box<dyn PendingConsent>>,
        lost: tokio::sync::watch::Receiver<bool>,
        now_ms: fn() -> i64,
    ) -> Self {
        Self {
            value: Some(value),
            deferred: None,
            sudo_expires_at_ms,
            stamp,
            authorization,
            program,
            card,
            log: CardLog::default(),
            lost,
            now_ms,
            spawned: false,
            rule: None,
            git_source: None,
        }
    }

    pub fn defer(&mut self, fetch: impl FnOnce() -> ApprovalFuture<'static, T> + Send + 'static) {
        self.value.take();
        self.deferred = Some(Box::new(fetch));
    }

    pub fn set_rule(&mut self, rule: Option<RuleLease>) {
        self.rule = rule;
    }

    pub fn set_git_source(&mut self, source: super::operations::GitCredentialSource) {
        self.git_source = Some(source);
    }

    pub fn git_source(&self) -> Option<super::operations::GitCredentialSource> {
        self.git_source
    }

    pub fn set_card_log(&mut self, log: CardLog) {
        self.log = log;
    }

    /// `deliver` can't see whether `send` really handed the secret over, so its
    /// caller takes this first and records the outcome.
    pub fn card_log(&self) -> CardLog {
        self.log.clone()
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn test_state(&self) -> (Option<&T>, bool) {
        (self.value.as_ref(), self.deferred.is_some())
    }

    /// Keep authorization and runtime loss fenced through process creation,
    /// even when the approved sudo command never asks for a password.
    pub async fn spawn_sudo<R>(&mut self, spawn: impl FnOnce() -> R) -> Result<R> {
        let result = if self.program != Program::Sudo || self.spawned {
            Err(self.nothing(NothingGiven::SudoNotStarted))
        } else {
            self.transfer(|approved| {
                approved.spawned = true;
                spawn()
            })
        };
        match result {
            Ok(result) => Ok(result),
            Err(error) => self.reject(error).await,
        }
    }

    pub async fn deliver<R>(mut self, send: impl FnOnce(T) -> R) -> Result<R> {
        if let Err(error) = self.transfer(|_| ()) {
            return self.reject(error).await;
        }
        if let Some(fetch) = self.deferred.take() {
            match fetch().await {
                Ok(value) => self.value = Some(value),
                Err(error) => {
                    // An ended command is the reason, whatever the vault said.
                    let error = if self.authorization.is_current(&self.stamp) {
                        error
                    } else {
                        self.nothing(NothingGiven::AskerEnded)
                    };
                    return self.reject(error).await;
                }
            }
        }
        if let Some(card) = &self.card {
            if card.settle().is_err() {
                let error = self.nothing(NothingGiven::ApprovalNotSaved);
                return self.reject(error).await;
            }
        }
        let result = self.transfer(|approved| {
            approved.card.take();
            send(
                approved
                    .value
                    .take()
                    .expect("approved material is consumed once"),
            )
        });
        match result {
            Ok(result) => Ok(result),
            Err(error) => self.reject(error).await,
        }
    }

    fn nothing(&self, reason: NothingGiven) -> Refusal<'static> {
        Refusal::nothing(self.program, reason)
    }

    // Both revocation and runtime loss wait for the synchronous handoff.
    // Keep both non-Send guards inside this function, never across an await.
    fn transfer<R>(&mut self, handoff: impl FnOnce(&mut Self) -> R) -> Result<R> {
        let authorization = self.authorization.clone();
        let _authorization = authorization
            .hold(&self.stamp)
            .ok_or_else(|| self.nothing(NothingGiven::AskerEnded))?;
        let lost = self.lost.clone();
        let lost = lost.borrow();
        if *lost {
            return Err(self.nothing(NothingGiven::RouteLost));
        }
        if self.value.is_none() && self.deferred.is_none() {
            return Err(self.nothing(NothingGiven::HandoffFailed));
        }
        let is_expired = |expiry: i64| (self.now_ms)() >= expiry;
        if self.sudo_expires_at_ms.is_some_and(is_expired) {
            return Err(self.nothing(NothingGiven::ApprovalRanOut));
        }
        if let Some(rule) = &self.rule {
            if rule.scope != AuthorizationStamp::from(&self.stamp) {
                return Err(self.nothing(NothingGiven::HandoffFailed));
            }
            if rule.expires_at_ms.is_some_and(is_expired) {
                return Err(self.nothing(NothingGiven::ApprovalRanOut));
            }
        }
        Ok(handoff(self))
    }

    async fn reject<R>(&mut self, error: Refusal<'static>) -> Result<R> {
        let error = self.log.refuse(error);
        drop(self.value.take());
        drop(self.deferred.take());
        self.spawned = true;
        if let Some(card) = self.card.take() {
            card.withdraw().await;
        }
        Err(error)
    }
}

impl<T> Drop for Approved<T> {
    fn drop(&mut self) {
        drop(self.value.take());
        if let Some(card) = self.card.take() {
            card.cancel_on_drop();
        }
    }
}

pub fn validate_sudo_password(value: &Material) -> Result<()> {
    if value.expose().len() > 1022
        || value
            .expose()
            .iter()
            .any(|b| matches!(b, b'\r' | b'\n' | 0))
    {
        Err(Refusal::SecretNotDelivered)
    } else {
        Ok(())
    }
}
