//! The transport boundary for document passages. Code indexing does not use this policy.

use std::time::{Duration, Instant};

use crate::config::{
    DocumentMeaning, RerankBackendKind, SearchConfig, SemanticBackend, SemanticBackendConfig,
};
use crate::search_state::rerank::{
    remote::RemoteReranker, synapse::SynapseReranker, RerankBackend, RerankDoc, RerankError,
    RerankFingerprint,
};
use crate::semantic_index::{QueryBudget, SemanticEmbeddingModel};
use crate::synapse_embed::{SynapseEmbeddingClient, SynapseEmbeddingError};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Destination {
    LocalEngine,
    Provider,
}

impl Destination {
    fn embedding(mode: DocumentMeaning, backend: SemanticBackend) -> Self {
        match (mode, backend) {
            (
                DocumentMeaning::Provider,
                SemanticBackend::OpenAiCompatible | SemanticBackend::Ollama,
            ) => Self::Provider,
            _ => Self::LocalEngine,
        }
    }

    fn ranking(mode: DocumentMeaning, backend: Option<RerankBackendKind>) -> Self {
        match (mode, backend) {
            (DocumentMeaning::Provider, Some(RerankBackendKind::Remote)) => Self::Provider,
            _ => Self::LocalEngine,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    OnBattery { retry_after_ms: u64 },
    Off,
    EngineMissing,
    ModelMissing { download_bytes: Option<u64> },
    Blocked,
    Timeout,
    TooLarge,
    Backend,
}

/// No provider error payload crosses this boundary: it can contain the submitted passage.
fn send<T>(
    mode: DocumentMeaning,
    destination: Destination,
    request: impl FnOnce() -> Result<T, Unavailable>,
) -> Result<T, Unavailable> {
    match (mode, destination) {
        (DocumentMeaning::Off, _) => return Err(Unavailable::Off),
        (DocumentMeaning::OnDevice, Destination::Provider) => return Err(Unavailable::Blocked),
        _ => {}
    }
    if !aft_base::read_deny::may_send() {
        return Err(Unavailable::Blocked);
    }
    request()
}

enum Embedder {
    Local(SynapseEmbeddingClient),
    Provider(Box<SemanticEmbeddingModel>),
}

pub struct DocumentEmbedding {
    model: Embedder,
    key: String,
    batch_size: usize,
}

impl DocumentEmbedding {
    pub fn discover(config: &SemanticBackendConfig) -> Result<Self, Unavailable> {
        match (
            config.documents,
            Destination::embedding(config.documents, config.backend),
        ) {
            (DocumentMeaning::Off, _) => Err(Unavailable::Off),
            (_, Destination::LocalEngine) => {
                let client =
                    SynapseEmbeddingClient::for_documents(config).map_err(|error| match error {
                        SynapseEmbeddingError::NoDocumentModel { download_bytes } => {
                            Unavailable::ModelMissing { download_bytes }
                        }
                        SynapseEmbeddingError::MissingConnectionFile
                        | SynapseEmbeddingError::Off(
                            aft_base::semantic_status::MeaningOff::EngineNotInstalled,
                        ) => Unavailable::EngineMissing,
                        _ => Unavailable::Backend,
                    })?;
                let metadata = client.metadata();
                let key = format!(
                    "synapse:{}:{}",
                    metadata.model,
                    client.identity().fingerprint
                );
                let batch_size = metadata.recommended_rows;
                Ok(Self {
                    model: Embedder::Local(client),
                    key,
                    batch_size,
                })
            }
            (_, Destination::Provider) => {
                // The code-index instruction is not a document model's query template.
                let mut document_config = config.clone();
                document_config.query_instruction = "off".into();
                let model = SemanticEmbeddingModel::from_config(&document_config)
                    .map_err(|_| Unavailable::Backend)?;
                let endpoint = config
                    .base_url
                    .as_deref()
                    .unwrap_or_default()
                    .trim_end_matches('/');
                let key = format!(
                    "{}:{}:{}",
                    config.backend.as_str(),
                    blake3::hash(endpoint.as_bytes()),
                    config.model
                );
                Ok(Self {
                    model: Embedder::Provider(Box::new(model)),
                    key,
                    batch_size: config.max_batch_size.max(1),
                })
            }
        }
    }

    fn destination(&self) -> Destination {
        match self.model {
            Embedder::Local(_) => Destination::LocalEngine,
            Embedder::Provider(_) => Destination::Provider,
        }
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    pub(crate) fn uses_provider(&self) -> bool {
        matches!(self.model, Embedder::Provider(_))
    }

    pub(crate) fn table_epoch(&self) -> Option<u64> {
        match &self.model {
            Embedder::Local(client) => Some(client.identity().table_epoch),
            Embedder::Provider(_) => None,
        }
    }

    pub fn batch_size(&self) -> usize {
        self.batch_size
    }

    pub fn waits_on_battery(&self) -> bool {
        matches!(&self.model, Embedder::Local(client) if client.document_fill_waits_on_battery())
    }

    pub fn batch(
        &mut self,
        mode: DocumentMeaning,
        passages: Vec<String>,
    ) -> Result<Vec<Option<Vec<f32>>>, Unavailable> {
        self.batch_with_priority(mode, passages, false)
    }

    pub(crate) fn batch_with_priority(
        &mut self,
        mode: DocumentMeaning,
        passages: Vec<String>,
        can_wait: bool,
    ) -> Result<Vec<Option<Vec<f32>>>, Unavailable> {
        send(mode, self.destination(), || match &mut self.model {
            Embedder::Local(client) => {
                client
                    .embed_batch_rows(&passages, can_wait)
                    .map_err(|error| match error {
                        SynapseEmbeddingError::LanePaused(pause)
                            if pause.cause == crate::synapse_embed::PauseCause::OnBattery =>
                        {
                            Unavailable::OnBattery {
                                retry_after_ms: pause.retry_after_ms.unwrap_or(900_000),
                            }
                        }
                        _ => Unavailable::Backend,
                    })
            }
            Embedder::Provider(model) => model
                .embed_document_passages(passages)
                .map(|vectors| vectors.into_iter().map(Some).collect())
                .map_err(|_| Unavailable::Backend),
        })
    }

    pub fn query(
        &mut self,
        mode: DocumentMeaning,
        text: &str,
        budget: QueryBudget,
    ) -> Result<Vec<f32>, Unavailable> {
        send(mode, self.destination(), || match &mut self.model {
            Embedder::Local(client) => client
                .embed_query(text, Duration::from_millis(budget.timeout_ms()))
                .map_err(|_| Unavailable::Backend),
            Embedder::Provider(model) => model
                .embed_query_cached(text, budget)
                .map_err(|_| Unavailable::Backend),
        })
    }
}

pub struct DocumentRanking {
    destination: Destination,
    model: Box<dyn RerankBackend>,
}

impl DocumentRanking {
    pub fn discover(
        semantic: &SemanticBackendConfig,
        search: &SearchConfig,
        deadline: Instant,
    ) -> Option<Self> {
        if semantic.documents == DocumentMeaning::Off {
            return None;
        }
        let config = search.rerank.as_ref();
        let destination =
            Destination::ranking(semantic.documents, config.and_then(|config| config.backend));
        let model: Box<dyn RerankBackend> = match destination {
            Destination::LocalEngine => {
                Box::new(SynapseReranker::for_documents(semantic, deadline)?)
            }
            Destination::Provider => {
                let config = config?;
                Box::new(
                    RemoteReranker::new(
                        config.endpoint.as_deref()?,
                        config
                            .model
                            .as_ref()
                            .filter(|model| !model.trim().is_empty())?
                            .clone(),
                        config
                            .api_key
                            .as_ref()
                            .and_then(aft_base::config::ApiKeyReference::environment_variable)
                            .map(str::to_owned),
                        config
                            .api_key
                            .as_ref()
                            .and_then(aft_base::config::ApiKeyReference::vault),
                        None,
                    )
                    .ok()?,
                )
            }
        };
        Some(Self { destination, model })
    }

    pub fn fingerprint(&self) -> RerankFingerprint {
        self.model.fingerprint()
    }

    pub fn score(
        &self,
        mode: DocumentMeaning,
        query: &str,
        passages: &[RerankDoc<'_>],
        deadline: Instant,
    ) -> Result<Vec<f32>, Unavailable> {
        send(mode, self.destination, || {
            self.model
                .score(query, passages, deadline)
                .map_err(|error| match error {
                    RerankError::Timeout => Unavailable::Timeout,
                    RerankError::Refused(reason)
                        if reason == "Synapse rerank request_too_large" =>
                    {
                        Unavailable::TooLarge
                    }
                    _ => Unavailable::Backend,
                })
        })
    }
}

#[cfg(test)]
#[path = "document_inference_tests.rs"]
mod tests;
