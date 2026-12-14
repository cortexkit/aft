use std::sync::Arc;

use aft_base::provider_vault::{ReadError, VaultCredential, VaultFuture, VaultSource};
use cortexkit_claustrum_client::{
    ClaustrumCredentialResolver, CredentialErrorClass, CredentialResolver, CredentialResolverError,
};
use subc_client_rs::SubcConsumer;

use super::SubcConsentTransport;

type SharedResolver = (Arc<SubcConsumer>, Arc<ClaustrumCredentialResolver>);

/// Use the consent transport's existing daemon consumer so the vault sees
/// AFT's own verified identity (`reserved:aft`), not an agent or project identity.
pub(super) struct ClaustrumSource {
    daemon: Arc<SubcConsentTransport>,
    resolver: tokio::sync::Mutex<Option<SharedResolver>>,
}

impl ClaustrumSource {
    pub(super) fn new(daemon: Arc<SubcConsentTransport>) -> Self {
        Self {
            daemon,
            resolver: tokio::sync::Mutex::new(None),
        }
    }

    async fn resolver(&self) -> Result<SharedResolver, ReadError> {
        let mut slot = self.resolver.lock().await;
        let consumer = self
            .daemon
            .consumer()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        let current = slot.get_or_insert_with(|| {
            let resolver = ClaustrumCredentialResolver::with_consumer(Arc::clone(&consumer));
            (Arc::clone(&consumer), Arc::new(resolver))
        });
        if !Arc::ptr_eq(&current.0, &consumer) {
            let resolver = ClaustrumCredentialResolver::with_consumer(Arc::clone(&consumer));
            *current = (consumer, Arc::new(resolver));
        }
        Ok(current.clone())
    }

    async fn classify(
        &self,
        consumer: &Arc<SubcConsumer>,
        error: &CredentialResolverError,
    ) -> ReadError {
        if error.class == CredentialErrorClass::Transport {
            let mut slot = self.resolver.lock().await;
            if slot
                .as_ref()
                .is_some_and(|(current, _)| Arc::ptr_eq(current, consumer))
            {
                *slot = None;
            }
            self.daemon.forget(consumer).await;
        }
        classify(error)
    }
}

impl VaultSource for ClaustrumSource {
    fn read_key<'a>(&'a self, id: &'a str) -> VaultFuture<'a, VaultCredential> {
        Box::pin(async move {
            let (consumer, resolver) = self.resolver().await?;
            match resolver.get_scoped(id).await {
                Ok(credential) => {
                    let version = credential
                        .record_version
                        .parse()
                        .map_err(|_| ReadError::InvalidKey)?;
                    VaultCredential::from_payload(credential.expose(), version)
                }
                Err(error) => Err(self.classify(&consumer, &error).await),
            }
        })
    }

    fn report_auth_failure<'a>(&'a self, id: &'a str, version: u64) -> VaultFuture<'a, ()> {
        Box::pin(async move {
            let (consumer, resolver) = self.resolver().await?;
            match resolver.report_auth_failure(id, version, 401).await {
                Ok(_) => Ok(()),
                Err(error) => Err(self.classify(&consumer, &error).await),
            }
        })
    }
}

fn classify(error: &CredentialResolverError) -> ReadError {
    use CredentialErrorClass as Class;
    match error.class {
        Class::Transient | Class::Transport | Class::Unavailable | Class::InvalidResponse => {
            ReadError::Unavailable
        }
        Class::Unclassified
            if error.code() == subc_protocol::error_codes::UNKNOWN_MODULE
                || subc_protocol::error_codes::is_retryable_route_open(error.code()) =>
        {
            ReadError::Unavailable
        }
        Class::CredentialAbsent => ReadError::NotFound,
        Class::Unauthorized => ReadError::NotGranted,
        Class::AuthRequired => ReadError::AuthRequired,
        _ if error.code() == "revoked" => ReadError::Revoked,
        _ => ReadError::Refused,
    }
}
