//! Construct embedding models for fills and for queries of an existing index.

use super::*;
use aft_base::config::{ApiKeyReference, DEFAULT_SEMANTIC_MODEL};
use aft_base::provider_vault::{send_with_vault_retry, sensitive_bearer, HeldKey};
use aft_base::spend_usage::{self, Attempt, Owner, Provider, WorkClass};
use reqwest::header::HeaderValue;
use std::sync::Weak;

#[derive(Clone)]
pub(crate) enum EmbeddingSelection {
    Configured,
    Synapse(Arc<Mutex<SynapseEmbeddingClient>>),
    BuiltinForCode,
}

impl EmbeddingSelection {
    pub(crate) fn resolve(
        config: &SemanticBackendConfig,
        pin: Option<&SynapseIdentity>,
    ) -> Result<Self, String> {
        use crate::synapse_embed::SynapseEmbeddingError;
        if config.backend != SemanticBackend::Synapse {
            return Ok(Self::Configured);
        }
        match SynapseEmbeddingClient::from_config_with_pin(config, pin) {
            Ok(client) => Ok(Self::Synapse(Arc::new(Mutex::new(client)))),
            Err(SynapseEmbeddingError::NoCodeModel) => Ok(Self::BuiltinForCode),
            Err(error) => Err(error.to_string()),
        }
    }

    pub(crate) fn discovered_model(&self) -> Option<(String, SynapseIdentity)> {
        let Self::Synapse(client) = self else {
            return None;
        };
        let client = client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some((client.metadata().model.clone(), client.identity().clone()))
    }

    pub(crate) fn effective_config<'a>(
        &self,
        config: &'a SemanticBackendConfig,
    ) -> std::borrow::Cow<'a, SemanticBackendConfig> {
        match self {
            Self::BuiltinForCode => std::borrow::Cow::Owned(builtin_code_config(config)),
            _ => std::borrow::Cow::Borrowed(config),
        }
    }
}

fn builtin_code_config(config: &SemanticBackendConfig) -> SemanticBackendConfig {
    SemanticBackendConfig {
        backend: SemanticBackend::Fastembed,
        model: DEFAULT_SEMANTIC_MODEL.into(),
        base_url: None,
        base_url_template: None,
        api_key: None,
        synapse_builtin_fallback: false,
        ..config.clone()
    }
}

impl SemanticEmbeddingEngine {
    /// The same backend for a query handle: the local query worker, the
    /// Synapse client is shared, not rebuilt.
    pub(super) fn share(&self) -> Self {
        match self {
            Self::Local(engine) => Self::Local(LocalEmbeddingEngine {
                model: Arc::clone(&engine.model),
                query_worker: Arc::clone(&engine.query_worker),
            }),
            Self::OpenAiCompatible {
                url_is_private,
                model,
                base_url,
                api_key,
                usage,
            } => Self::OpenAiCompatible {
                url_is_private: *url_is_private,
                model: model.clone(),
                base_url: base_url.clone(),
                api_key: api_key.clone(),
                usage: usage.clone(),
            },
            Self::Ollama {
                url_is_private,
                model,
                base_url,
            } => Self::Ollama {
                url_is_private: *url_is_private,
                model: model.clone(),
                base_url: base_url.clone(),
            },
            Self::Synapse(client) => Self::Synapse(Arc::clone(client)),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) enum OpenAiApiKey {
    Standalone {
        env_name: String,
        header: HeaderValue,
    },
    Vault(Weak<HeldKey>),
}

impl std::fmt::Debug for SemanticEmbeddingModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SemanticEmbeddingModel")
            .field("backend", &self.backend)
            .field("engine", &self.engine)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for SemanticEmbeddingEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OpenAiCompatible { api_key, .. } => f
                .debug_struct("OpenAiCompatible")
                .field("api_key", api_key)
                .finish_non_exhaustive(),
            Self::Ollama { .. } => f.write_str("Ollama(..)"),
            Self::Local(_) => f.write_str("Local(..)"),
            Self::Synapse(_) => f.write_str("Synapse(..)"),
        }
    }
}

pub(super) fn send_authenticated_embedding(
    mut send: impl FnMut(Option<HeaderValue>, Duration) -> Result<EmbeddingExchange, String>,
    api_key: Option<&OpenAiApiKey>,
    policy: EmbeddingRequestPolicy,
) -> Result<(EmbeddingExchange, bool), String> {
    let timeout = policy.request_timeout();
    // A build sends file text. The files under `sandbox.read_deny` can change
    // while a request waits to be repeated.
    let mut send = |header, remaining| {
        if matches!(policy, EmbeddingRequestPolicy::Build(_)) && !aft_base::read_deny::may_send() {
            return Err(aft_base::read_deny::NOT_SENT.to_string());
        }
        send(header, remaining)
    };
    match api_key {
        Some(OpenAiApiKey::Vault(key)) => {
            let unavailable = || {
                let query_marker = match policy {
                    EmbeddingRequestPolicy::Query(budget) => {
                        query_embedding_timeout_marker(budget.timeout_ms)
                    }
                    EmbeddingRequestPolicy::Build(_) => String::new(),
                };
                format!("{query_marker}{TRANSIENT_EMBEDDING_MARKER}CortexKit vault has no usable embedding API key within the request deadline")
            };
            let key = key.upgrade().ok_or_else(&unavailable)?;
            send_with_vault_retry(
                &key,
                Instant::now()
                    .checked_add(timeout)
                    .ok_or_else(&unavailable)?,
                unavailable,
                |header, remaining| send(Some(header), remaining),
                |exchange| {
                    matches!(
                        exchange,
                        EmbeddingExchange::Response {
                            status: reqwest::StatusCode::UNAUTHORIZED,
                            ..
                        }
                    )
                },
            )
        }
        Some(OpenAiApiKey::Standalone { header, .. }) => {
            send(Some(header.clone()), timeout).map(|response| (response, false))
        }
        None => send(None, timeout).map(|response| (response, false)),
    }
}

pub(super) fn probe_error(error: String, private_url: bool) -> String {
    if private_url {
        "embedding backend unreachable (connection refused or connect failure)".into()
    } else {
        error
    }
}

/// The HTTP client for one request to the embedding server. The error means that
/// the server can't be found now, so another try later makes sense.
pub(super) fn server_client(
    base_url: &str,
    url_is_private: bool,
    policy: EmbeddingRequestPolicy,
) -> Result<Client, String> {
    let url = Url::parse(base_url).map_err(|error| format!("invalid base_url: {error}"))?;
    aft_net::model_server::client(&url, policy.request_timeout()).map_err(|error| {
        let error = format!(
            "embedding backend unreachable (connection refused or connect failure): {error}"
        );
        let error = probe_error(error, url_is_private);
        format!("{TRANSIENT_EMBEDDING_MARKER}{error}")
    })
}

fn normalized_config_url(raw: &str, config: &SemanticBackendConfig) -> Result<String, String> {
    normalize_base_url(raw).map_err(|error| {
        if config.base_url_template.is_some() {
            "invalid base_url".into()
        } else {
            error
        }
    })
}

/// Normalize a user-trusted base URL: validate scheme and strip its trailing slash.
pub(super) fn normalize_base_url(raw: &str) -> Result<String, String> {
    let parsed = Url::parse(raw).map_err(|error| format!("invalid base_url: {error}"))?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(format!(
            "unsupported URL scheme '{}' — only http:// and https:// are allowed",
            scheme
        ));
    }
    Ok(parsed.to_string().trim_end_matches('/').to_string())
}

impl SemanticEmbeddingModel {
    pub(crate) fn embed_document_passages(
        &mut self,
        texts: Vec<String>,
    ) -> Result<Vec<Vec<f32>>, String> {
        // The vector store keys on the exact text. Do not retry an oversized
        // document passage with the shortened code-index fallback.
        let budget = self.build_request_budget(texts.len());
        self.embed_texts(texts, EmbeddingRequestPolicy::Build(budget))
    }

    /// Match the credential identity without resolving or comparing secret values.
    #[doc(hidden)]
    pub fn uses_api_key_reference(&self, reference: Option<&ApiKeyReference>) -> bool {
        let SemanticEmbeddingEngine::OpenAiCompatible { api_key, .. } = &self.engine else {
            return true;
        };
        match (api_key, reference) {
            (None, None) => true,
            (Some(OpenAiApiKey::Standalone { env_name, .. }), Some(reference)) => {
                reference.environment_variable() == Some(env_name.as_str())
            }
            (Some(OpenAiApiKey::Vault(key)), Some(reference)) => reference
                .vault()
                .and_then(|reference| reference.held().ok())
                .is_some_and(|current| key.ptr_eq(&current)),
            _ => false,
        }
    }

    pub fn from_config(config: &SemanticBackendConfig) -> Result<Self, String> {
        Self::from_selection(config, EmbeddingSelection::resolve(config, None)?, false)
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
        Self::from_selection(config, EmbeddingSelection::resolve(config, pin)?, true)
    }

    /// Use the vector plane's producer, not a fresh discovery result, when
    /// embedding a query for vectors already indexed by the built-in model.
    #[doc(hidden)]
    pub fn from_builtin_code_model_for_query(
        config: &SemanticBackendConfig,
    ) -> Result<Self, String> {
        Self::from_selection(config, EmbeddingSelection::BuiltinForCode, true)
    }

    pub(super) fn fingerprint_config(
        &self,
        config: &SemanticBackendConfig,
        dimension: usize,
    ) -> SemanticIndexFingerprint {
        if self.backend == SemanticBackend::Fastembed && config.backend == SemanticBackend::Synapse
        {
            SemanticIndexFingerprint::from_config(&builtin_code_config(config), dimension)
        } else {
            SemanticIndexFingerprint::from_config(config, dimension)
        }
    }

    pub(crate) fn from_selection(
        config: &SemanticBackendConfig,
        selection: EmbeddingSelection,
        local_query_only: bool,
    ) -> Result<Self, String> {
        let effective = selection.effective_config(config);
        let config = effective.as_ref();
        let timeout_ms = configured_embedding_timeout_ms(config);
        let max_batch_size = if config.max_batch_size == 0 {
            DEFAULT_MAX_BATCH_SIZE
        } else {
            config.max_batch_size
        };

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
                let base_url = normalized_config_url(raw, config)?;
                let usage = url::Url::parse(&base_url).ok().and_then(|url| {
                    Provider::from_endpoint(
                        &url,
                        &model,
                        config
                            .api_key
                            .as_ref()
                            .and_then(ApiKeyReference::vault)
                            .map(aft_base::config::VaultApiKey::credential_id),
                        WorkClass::Embedding,
                    )
                });

                let reference = config.api_key.as_ref();
                let api_key = if let Some(vault) = reference.and_then(ApiKeyReference::vault) {
                    Some(OpenAiApiKey::Vault(vault.held()?))
                } else if let Some(var_name) =
                    reference.and_then(ApiKeyReference::environment_variable)
                {
                    let key = zeroize::Zeroizing::new(
                        aft_base::environment::non_empty_var(var_name).ok_or_else(|| format!(
                            "Environment variable {var_name} is not set or is empty; ignoring semantic.api_key."
                        ))?,
                    );
                    let header = sensitive_bearer(key.as_bytes())
                        .map_err(|_| "openai compatible API key cannot be sent as a header")?;
                    Some(OpenAiApiKey::Standalone {
                        env_name: var_name.to_owned(),
                        header,
                    })
                } else {
                    None
                };

                SemanticEmbeddingEngine::OpenAiCompatible {
                    url_is_private: config.base_url_template.is_some(),
                    model,
                    base_url,
                    api_key,
                    usage,
                }
            }
            SemanticBackend::Ollama => {
                let raw = config
                    .base_url
                    .as_ref()
                    .ok_or_else(|| "base_url is required for ollama backend".to_string())?;
                let base_url = normalized_config_url(raw, config)?;

                SemanticEmbeddingEngine::Ollama {
                    url_is_private: config.base_url_template.is_some(),
                    model,
                    base_url,
                }
            }
            SemanticBackend::Synapse => {
                let EmbeddingSelection::Synapse(client) = selection else {
                    unreachable!("Synapse model discovery precedes model construction")
                };
                SemanticEmbeddingEngine::Synapse(client)
            }
        };
        let (max_batch_size, synapse_default_pin, synapse_default_model) = match &engine {
            SemanticEmbeddingEngine::Synapse(client) => {
                let client = client
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (
                    client.metadata().recommended_rows,
                    config.model.is_empty().then(|| client.identity().clone()),
                    config
                        .model
                        .is_empty()
                        .then(|| client.metadata().model.clone()),
                )
            }
            _ => (max_batch_size, None, None),
        };
        let query_instruction = SemanticBackendConfig::resolve_query_instruction(
            config.backend,
            synapse_default_model.as_deref().unwrap_or(&config.model),
            &config.query_instruction,
        )
        .map(str::to_string);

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
            synapse_default_model,
            query_embedding_cache,
            query_flights: Arc::default(),
            local_query_last_ok_log: Arc::default(),
            query_instruction,
            query_instruction_logged: false,
            query_instruction_root: config.route_project_root.clone(),
        })
    }

    /// A handle that embeds queries with this model's backend, query cache and
    /// in-flight queries, so a caller can let go of the mutex that holds this
    /// model before the backend round trip. A query whose vector is cached
    /// then never waits behind another query's round trip.
    ///
    /// The handle shares what must stay single: the query cache, the
    /// texts being embedded, the local query worker (whose calls still take
    /// turns) and the Synapse client (whose calls take turns on its mutex).
    /// An HTTP backend's calls run side by side, each with its own budget.
    /// What a query learns about the backend (its dimension) stays on the
    /// handle until [`Self::adopt_query_dimension`] copies it back.
    /// The handle keeps the instruction selected by the caller's current settings.
    pub fn share_for_query(&mut self, instruction_setting: &str) -> Self {
        // Keep the discovered model separate from the configured name so that
        // auto instructions work without making Synapse's default an explicit model request.
        let instruction = SemanticBackendConfig::resolve_query_instruction(
            self.backend,
            self.synapse_default_model.as_deref().unwrap_or(&self.model),
            instruction_setting,
        );
        if self.query_instruction.as_deref() != instruction {
            self.query_instruction = instruction.map(str::to_string);
            self.query_instruction_logged = false;
        }
        self.log_query_instruction_once();
        Self {
            backend: self.backend,
            model: self.model.clone(),
            base_url: self.base_url.clone(),
            timeout_ms: self.timeout_ms,
            max_batch_size: self.max_batch_size,
            adaptive_build_batch_size: self.adaptive_build_batch_size,
            successful_build_batches_at_size: self.successful_build_batches_at_size,
            per_item_ema_ms: self.per_item_ema_ms,
            dimension: self.dimension,
            engine: self.engine.share(),
            synapse_default_pin: self.synapse_default_pin.clone(),
            synapse_default_model: self.synapse_default_model.clone(),
            query_embedding_cache: Arc::clone(&self.query_embedding_cache),
            query_flights: Arc::clone(&self.query_flights),
            local_query_last_ok_log: Arc::clone(&self.local_query_last_ok_log),
            query_instruction: self.query_instruction.clone(),
            query_instruction_logged: true,
            query_instruction_root: self.query_instruction_root.clone(),
        }
    }
}

pub(super) fn embed_openai(
    url_is_private: bool,
    model: &str,
    base_url: &str,
    api_key: Option<&OpenAiApiKey>,
    texts: &[String],
    policy: EmbeddingRequestPolicy,
    usage: Option<(&Provider, Owner)>,
) -> Result<Vec<Vec<f32>>, String> {
    let endpoint = build_openai_embeddings_endpoint(base_url);
    let client = server_client(base_url, url_is_private, policy)?;
    // Embed arbitrary source text as text even if the server accepts image inputs.
    let sanitized_texts: Vec<Cow<'_, str>> = texts
        .iter()
        .map(|text| neutralize_image_data_uris(text))
        .collect();
    let body = serde_json::json!({"input": sanitized_texts, "model": model});
    let raw = send_embedding_request(
        // `.json()` sets Content-Type; OpenAI rejects a duplicate header.
        || client.post(&endpoint).json(&body),
        "openai compatible",
        policy,
        api_key,
        usage,
    )?;

    #[derive(Deserialize)]
    struct OpenAiResponse {
        data: Vec<OpenAiEmbeddingResult>,
    }

    #[derive(Deserialize)]
    struct OpenAiEmbeddingResult {
        embedding: Vec<f32>,
        index: Option<u32>,
    }

    let parsed: OpenAiResponse = serde_json::from_str(&raw).map_err(|error| {
        if api_key.is_some() {
            "invalid openai compatible response".into()
        } else {
            format!("invalid openai compatible response: {error}")
        }
    })?;
    if parsed.data.len() != texts.len() {
        return Err(format!(
            "openai compatible response returned {} embeddings for {} inputs",
            parsed.data.len(),
            texts.len()
        ));
    }
    let mut vectors = vec![Vec::new(); parsed.data.len()];
    for (i, item) in parsed.data.into_iter().enumerate() {
        let index = item.index.unwrap_or(i as u32) as usize;
        if index >= vectors.len() {
            return Err("openai compatible response contains invalid vector index".into());
        }
        vectors[index] = item.embedding;
    }
    if vectors.iter().any(Vec::is_empty) {
        return Err("openai compatible response contained missing vectors".into());
    }
    Ok(vectors)
}

pub(super) fn report_exchange(attempt: Attempt, exchange: &EmbeddingExchange) {
    #[derive(Deserialize)]
    struct UsageEnvelope {
        usage: Option<serde_json::Value>,
    }

    match exchange {
        EmbeddingExchange::Response { status, body } if status.is_success() => {
            let tokens = body
                .as_ref()
                .ok()
                .and_then(|raw| serde_json::from_str::<UsageEnvelope>(raw).ok())
                .and_then(|parsed| parsed.usage)
                .and_then(|usage| usage.get("total_tokens")?.as_i64());
            attempt.report(tokens);
        }
        EmbeddingExchange::SendFailed(error) if spend_usage::outcome_unknown(error) => {
            attempt.report(None)
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synapse_embed::pause_test_support::{
        models_list_default_sample, with_fake_synapse_catalog, START,
    };
    use aft_base::provider_vault::{ProviderVault, VaultCredential, VaultFuture, VaultSource};

    const FIRST: &str = "fixture-vault-token-first";
    const SECOND: &str = "fixture-vault-token-second";

    #[derive(Debug, PartialEq, Eq)]
    enum VaultCall {
        Read,
        Report(u64),
    }

    struct StubVault {
        calls: std::sync::mpsc::Sender<VaultCall>,
        reads: AtomicUsize,
    }

    impl VaultSource for StubVault {
        fn read_key<'a>(&'a self, id: &'a str) -> VaultFuture<'a, VaultCredential> {
            Box::pin(async move {
                assert_eq!(id, "apikey:example");
                let version = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
                self.calls.send(VaultCall::Read).unwrap();
                let token = if version == 1 { FIRST } else { SECOND };
                VaultCredential::from_payload(token.as_bytes(), version as u64)
            })
        }

        fn report_auth_failure<'a>(&'a self, id: &'a str, version: u64) -> VaultFuture<'a, ()> {
            Box::pin(async move {
                assert_eq!(id, "apikey:example");
                self.calls.send(VaultCall::Report(version)).unwrap();
                Ok(())
            })
        }
    }

    #[test]
    fn semantic_vault_authorization_header_is_reread_and_second_401_reports_that_version() {
        use std::io::{self, BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            for token in [FIRST, SECOND] {
                let deadline = Instant::now() + Duration::from_secs(15);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "provider request never arrived");
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("provider accept failed: {error}"),
                    }
                };
                // Winsock inherits the listener's nonblocking mode on accept.
                // Only accept should poll; wait for request bytes with a timeout.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut matched = false;
                let mut content_length = None;
                let mut reader = BufReader::new(&stream);
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("authorization") {
                            matched = value.trim() == format!("Bearer {token}");
                        } else if name.eq_ignore_ascii_case("content-length") {
                            content_length = Some(value.trim().parse().unwrap());
                        }
                    }
                }
                assert!(
                    matched,
                    "provider did not receive the expected vault credential"
                );
                // Closing with unread POST data can reset the socket and hide the 401.
                // Drain through the same reader because it may already hold body bytes.
                let content_length =
                    content_length.expect("embedding POST must send Content-Length");
                let drained = io::copy(&mut reader.take(content_length), &mut io::sink()).unwrap();
                assert_eq!(
                    drained, content_length,
                    "embedding POST body was incomplete"
                );
                // A provider can reflect the credential in an error response.
                write!(stream, "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", token.len(), token).unwrap();
            }
        });
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let (calls, events) = std::sync::mpsc::channel();
        let source = Arc::new(StubVault {
            calls,
            reads: AtomicUsize::new(0),
        });
        let vault = ProviderVault::new(source, runtime.handle().clone());
        let mut config = aft_base::config::Config::default();
        config.semantic = SemanticBackendConfig {
            backend: SemanticBackend::OpenAiCompatible,
            model: "test-model".into(),
            base_url: Some(format!("http://{address}/v1")),
            api_key: Some(serde_json::from_str(r#""{vault:apikey:example}""#).unwrap()),
            ..SemanticBackendConfig::default()
        };
        config.attach_provider_vault(Some(&vault));
        let next_event = || events.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(next_event(), VaultCall::Read);
        let held = config
            .semantic
            .api_key
            .as_ref()
            .unwrap()
            .vault()
            .unwrap()
            .held()
            .unwrap();
        let read_deadline = Instant::now() + Duration::from_secs(15);
        while held.upgrade().unwrap().current().is_none() {
            assert!(
                Instant::now() < read_deadline,
                "read-ahead key was not installed"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut model = SemanticEmbeddingModel::from_config_for_query(&config.semantic).unwrap();
        let standalone = OpenAiApiKey::Standalone {
            env_name: "AFT_EMBEDDING_CONFIG_TEST_KEY".into(),
            header: sensitive_bearer(FIRST.as_bytes()).unwrap(),
        };
        for value in [format!("{standalone:?}"), format!("{model:?}")] {
            assert!(!value.contains(FIRST) && !value.contains(SECOND));
        }
        let budget = QueryBudget::from_config(&config.semantic);
        let error = model.embed_query_cached("first query", budget).unwrap_err();
        assert!(error.contains("HTTP 401"), "{error}");
        assert!(!error.contains(FIRST) && !error.contains(SECOND));
        assert_eq!(next_event(), VaultCall::Read);
        assert_eq!(next_event(), VaultCall::Report(2));
        server.join().unwrap();
        let error = model.embed_query_cached("next query", budget).unwrap_err();
        assert!(error.contains("no usable embedding API key"), "{error}");
        assert!(events.try_recv().is_err(), "another request read the vault");
    }

    #[test]
    fn config_provider_env_builds_a_sensitive_embedding_bearer() {
        use aft_base::config_resolve::{resolve_config, ConfigTier};

        let _lock = aft_base::test_env::process_env_lock();
        std::env::set_var("AFT_EMBEDDING_CONFIG_TEST_KEY", "embedding-fixture-key");
        let resolved = resolve_config(&[ConfigTier {
            tier: "user".into(),
            source: "user.jsonc".into(),
            doc: r#"{"semantic":{"backend":"openai_compatible","base_url":"http://localhost:1/v1","api_key":"{env:AFT_EMBEDDING_CONFIG_TEST_KEY}"}}"#.into(),
        }]);
        let model = SemanticEmbeddingModel::from_config_for_query(&resolved.config.semantic);
        std::env::remove_var("AFT_EMBEDDING_CONFIG_TEST_KEY");
        assert!(resolved.errors.is_empty(), "{:?}", resolved.errors);
        let model = model.unwrap();
        assert!(model.uses_api_key_reference(resolved.config.semantic.api_key.as_ref()));
        assert!(!model.uses_api_key_reference(None));
        let SemanticEmbeddingEngine::OpenAiCompatible {
            api_key: Some(OpenAiApiKey::Standalone { header, .. }),
            ..
        } = model.engine
        else {
            panic!("expected a standalone embedding bearer")
        };
        assert!(header.is_sensitive());
        assert_eq!(header.as_bytes(), b"Bearer embedding-fixture-key");
    }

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
                        let mut model =
                            SemanticEmbeddingModel::from_config_for_query(&config).unwrap();
                        assert_eq!(model.model, configured_name);
                        let original = model.query_instruction.clone();
                        assert_eq!(model.share_for_query("off").query_instruction, None);
                        let reselected = model.share_for_query("auto").query_instruction;
                        assert_eq!(reselected, original);
                        reselected
                    },
                )
            };
            let explicit = instruction(name);
            assert_eq!(explicit.as_deref(), expected, "explicit {name}");
            assert_eq!(instruction(""), explicit, "default {name}");
        }
    }
}
