//! Construct embedding models for fills and for queries of an existing index.

use super::*;

impl SemanticEmbeddingModel {
    pub fn from_config(config: &SemanticBackendConfig) -> Result<Self, String> {
        Self::from_config_with_timeout_ms(
            config,
            configured_embedding_timeout_ms(config),
            false,
            None,
        )
    }

    pub fn from_config_for_query(config: &SemanticBackendConfig) -> Result<Self, String> {
        Self::from_config_for_pinned_query(config, None)
    }

    #[doc(hidden)]
    pub fn from_config_for_pinned_query(
        config: &SemanticBackendConfig,
        pin: Option<&SynapseIdentity>,
    ) -> Result<Self, String> {
        if pin.is_some() && (config.backend != SemanticBackend::Synapse || !config.model.is_empty())
        {
            return Err("The meaning index uses a different embedding configuration".into());
        }
        // Keep the configured timeout for build requests; QueryBudget overrides
        // each interactive request. Local queries select only the warm query session.
        Self::from_config_with_timeout_ms(
            config,
            configured_embedding_timeout_ms(config),
            true,
            pin,
        )
    }

    fn from_config_with_timeout_ms(
        config: &SemanticBackendConfig,
        timeout_ms: u64,
        local_query_only: bool,
        pin: Option<&SynapseIdentity>,
    ) -> Result<Self, String> {
        let max_batch_size = if config.max_batch_size == 0 {
            DEFAULT_MAX_BATCH_SIZE
        } else {
            config.max_batch_size
        };

        let api_key_env = normalize_api_key(config.api_key_env.clone());
        let model = config.model.clone();

        let query_embedding_cache = Arc::new(Mutex::new(QueryEmbeddingCache::default()));

        let engine = match config.backend {
            SemanticBackend::Fastembed => {
                let cache_dir = config.local_cache_dir.as_deref();
                let local = if local_query_only {
                    LocalEmbedder::with_query_cache_dir(&model, cache_dir)?
                } else {
                    LocalEmbedder::with_cache_dir(&model, cache_dir)?
                };
                SemanticEmbeddingEngine::Local(LocalEmbeddingEngine::new(
                    Box::new(local),
                    Some(Box::new(LocalEmbedder::with_query_cache_dir(
                        &model, cache_dir,
                    )?)),
                    Arc::clone(&query_embedding_cache),
                )?)
            }
            SemanticBackend::OpenAiCompatible => {
                let raw = config.base_url.as_ref().ok_or_else(|| {
                    "base_url is required for openai_compatible backend".to_string()
                })?;
                let base_url = normalize_base_url(raw)?;

                let api_key = match api_key_env {
                    Some(var_name) => Some(env::var(&var_name).map_err(|_| {
                        format!("missing api_key_env '{var_name}' for openai_compatible backend")
                    })?),
                    None => None,
                };

                SemanticEmbeddingEngine::OpenAiCompatible {
                    client: crate::platform_tls::blocking_client()?,
                    model,
                    base_url,
                    api_key,
                }
            }
            SemanticBackend::Ollama => {
                let raw = config
                    .base_url
                    .as_ref()
                    .ok_or_else(|| "base_url is required for ollama backend".to_string())?;
                let base_url = normalize_base_url(raw)?;

                SemanticEmbeddingEngine::Ollama {
                    client: crate::platform_tls::blocking_client()?,
                    model,
                    base_url,
                }
            }
            SemanticBackend::Synapse => SemanticEmbeddingEngine::Synapse(Arc::new(Mutex::new(
                SynapseEmbeddingClient::from_config_with_pin(config, pin)
                    .map_err(|error| error.to_string())?,
            ))),
        };
        let mut query_instruction = config.resolved_query_instruction().map(str::to_string);
        let (max_batch_size, synapse_default_pin) = match &engine {
            SemanticEmbeddingEngine::Synapse(client) => {
                let client = client
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if config.model.is_empty() && config.query_instruction == "auto" {
                    // Resolve the instruction from the discovered model without turning
                    // default selection into an explicit model request.
                    let discovered = SemanticBackendConfig {
                        model: client.metadata().model.clone(),
                        ..config.clone()
                    };
                    query_instruction = discovered.resolved_query_instruction().map(str::to_string);
                }
                (
                    client.metadata().recommended_rows,
                    config.model.is_empty().then(|| client.identity().clone()),
                )
            }
            _ => (max_batch_size, None),
        };

        Ok(Self {
            backend: config.backend,
            model: config.model.clone(),
            base_url: config.base_url.clone(),
            timeout_ms,
            max_batch_size,
            adaptive_build_batch_size: max_batch_size,
            successful_build_batches_at_size: 0,
            per_item_ema_ms: None,
            dimension: None,
            engine,
            synapse_default_pin,
            query_embedding_cache,
            query_flights: Arc::default(),
            local_query_last_ok_log: Arc::default(),
            query_instruction,
            query_instruction_logged: false,
            query_instruction_root: config.route_project_root.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synapse_embed::pause_test_support::{
        models_list_default_sample, with_fake_synapse_catalog, START,
    };

    #[test]
    fn synapse_default_model_resolves_auto_query_instruction() {
        for (sample, name, expected) in [
            (
                "both-tasks-marked",
                "qwen3-embedding-0.6b-metal",
                Some(crate::config::QWEN3_EMBEDDING_MODEL_CARD_RETRIEVAL_TASK),
            ),
            ("one-pair-installed", "gte-modernbert-base-metal", None),
        ] {
            let instruction = |configured_name: &str| {
                with_fake_synapse_catalog(
                    models_list_default_sample(sample),
                    Arc::new(std::sync::atomic::AtomicU64::new(START)),
                    START,
                    |_| unreachable!("discovery does not embed"),
                    |mut config, _| {
                        config.model = configured_name.into();
                        config.query_instruction = "auto".into();
                        let model = SemanticEmbeddingModel::from_config_for_query(&config).unwrap();
                        assert_eq!(model.model, configured_name);
                        model.query_instruction
                    },
                )
            };
            let explicit = instruction(name);
            assert_eq!(explicit.as_deref(), expected, "explicit {name}");
            assert_eq!(instruction(""), explicit, "default {name}");
        }
    }
}
