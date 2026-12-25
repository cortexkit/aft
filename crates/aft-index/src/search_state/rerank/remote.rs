use std::sync::Weak;
use std::time::{Duration, Instant};

use aft_base::config::VaultApiKey;
use aft_base::provider_vault::{send_with_vault_retry, sensitive_bearer, HeldKey};
use aft_base::spend_usage::{self, Provider, WorkClass};
use reqwest::header::{HeaderValue, AUTHORIZATION};
use serde_json::{json, Value};

use super::{RerankBackend, RerankDoc, RerankError, RerankFingerprint};

/// `tei+http://` and `tei+https://` select the TEI wire format without a new config key.
#[derive(Debug)]
pub(crate) struct RemoteReranker {
    endpoint: String,
    model: String,
    api_key_env: Option<String>,
    vault_key: Option<Weak<HeldKey>>,
    max_batch: usize,
    tei: bool,
    usage: Option<Provider>,
}

impl RemoteReranker {
    pub(crate) fn new(
        endpoint: &str,
        model: String,
        api_key_env: Option<String>,
        api_key: Option<&VaultApiKey>,
        max_batch: Option<usize>,
    ) -> Result<Self, RerankError> {
        let (endpoint, tei) = endpoint
            .strip_prefix("tei+")
            .map_or((endpoint, false), |url| (url, true));
        let url = url::Url::parse(endpoint)
            .map_err(|_| RerankError::Refused("invalid rerank endpoint".into()))?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(RerankError::Refused("rerank endpoint must be an HTTP(S) base URL without credentials, query or fragment".into()));
        }
        let vault_key = api_key
            .map(|key| {
                key.held()
                    .map_err(|error| RerankError::Refused(error.into()))
            })
            .transpose()?;
        // Hugging Face Text Embeddings Inference (TEI) is the self-hosted
        // rerank server, not a metered provider API.
        let usage = (!tei)
            .then(|| {
                Provider::from_endpoint(
                    &url,
                    &model,
                    api_key.map(VaultApiKey::credential_id),
                    WorkClass::Rerank,
                )
            })
            .flatten();
        Ok(Self {
            endpoint: endpoint.trim_end_matches('/').into(),
            model,
            api_key_env,
            vault_key,
            max_batch: max_batch.unwrap_or(20).max(1),
            tei,
            usage,
        })
    }
}

impl RerankBackend for RemoteReranker {
    fn fingerprint(&self) -> RerankFingerprint {
        RerankFingerprint {
            backend: "remote",
            model: self.model.clone(),
            revision: format!(
                "{}:{}",
                if self.tei { "tei" } else { "rerank" },
                self.endpoint
            ),
        }
    }
    fn max_batch(&self) -> usize {
        self.max_batch
    }
    fn score(
        &self,
        query: &str,
        docs: &[RerankDoc<'_>],
        deadline: Instant,
    ) -> Result<Vec<f32>, RerankError> {
        if docs.len() > self.max_batch {
            return Err(RerankError::Refused(
                "rerank batch exceeds configured maximum".into(),
            ));
        }
        if docs.is_empty() {
            return Ok(Vec::new());
        }
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|time| !time.is_zero())
            .ok_or(RerankError::Timeout)?;
        let url = url::Url::parse(&self.endpoint)
            .map_err(|_| RerankError::Refused("invalid rerank endpoint".into()))?;
        let client =
            aft_net::model_server::client(&url, remaining).map_err(RerankError::Unavailable)?;
        let documents: Vec<_> = docs.iter().map(|doc| doc.text).collect();
        let body = if self.tei {
            json!({"query": query, "texts": documents})
        } else {
            json!({"model": self.model, "query": query, "documents": documents, "top_n": docs.len()})
        };
        let send = |header: Option<HeaderValue>, remaining: Duration| {
            if !aft_base::read_deny::may_send() {
                return Err(RerankError::Unavailable(
                    aft_base::read_deny::NOT_SENT.into(),
                ));
            }
            let mut request = client.post(format!("{}/rerank", self.endpoint)).json(&body);
            if let Some(header) = header {
                request = request.header(AUTHORIZATION, header);
            }
            let mut usage = self
                .usage
                .as_ref()
                .and_then(|provider| provider.prepare(spend_usage::current_owner()));
            if let Some(usage) = &mut usage {
                usage.mark_send_time();
            }
            match request.timeout(remaining).send() {
                Ok(response) => Ok((response, usage)),
                Err(error) => {
                    if let Some(usage) = usage.filter(|_| spend_usage::outcome_unknown(&error)) {
                        usage.report(None);
                    }
                    Err(http_error(error))
                }
            }
        };
        let (response, usage) = if let Some(key) = &self.vault_key {
            let key = key.upgrade().ok_or(RerankError::Timeout)?;
            send_with_vault_retry(
                &key,
                deadline,
                || RerankError::Timeout,
                |header, remaining| send(Some(header), remaining),
                |(response, _)| response.status() == reqwest::StatusCode::UNAUTHORIZED,
            )?
            .0
        } else {
            let header = self
                .api_key_env
                .as_deref()
                .map(environment_bearer)
                .transpose()?;
            // Recompute after the name was looked up, so that consumes the caller's budget.
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .filter(|time| !time.is_zero())
                .ok_or(RerankError::Timeout)?;
            send(header, remaining)?
        };
        let status = response.status();
        if !status.is_success() {
            return Err(if status.is_client_error() {
                RerankError::Refused(format!("rerank HTTP {}", status.as_u16()))
            } else {
                RerankError::Unavailable(format!("rerank HTTP {}", status.as_u16()))
            });
        }
        let value = response.json::<Value>();
        if let Some(usage) = usage {
            usage.report(
                value
                    .as_ref()
                    .ok()
                    .and_then(|reply| reply.pointer("/usage/total_tokens")?.as_i64()),
            );
        }
        let value = value.map_err(http_error)?;
        parse_scores(&value, docs.len(), self.tei)
    }
}

fn environment_bearer(name: &str) -> Result<HeaderValue, RerankError> {
    let key = zeroize::Zeroizing::new(
        std::env::var(name)
            .ok()
            .filter(|key| !key.is_empty())
            .ok_or_else(|| {
                RerankError::Unavailable("rerank API key environment variable is unset".into())
            })?,
    );
    sensitive_bearer(key.as_bytes())
        .map_err(|_| RerankError::Refused("rerank API key cannot be sent as a header".into()))
}

fn http_error(error: reqwest::Error) -> RerankError {
    if error.is_timeout() {
        RerankError::Timeout
    } else if error.is_connect() {
        RerankError::Unavailable("rerank connection failed".into())
    } else {
        RerankError::Failed("invalid rerank HTTP response".into())
    }
}

fn parse_scores(value: &Value, count: usize, tei: bool) -> Result<Vec<f32>, RerankError> {
    let fail = || {
        RerankError::Failed(
            "rerank response must contain one finite score in [0,1] per document index".into(),
        )
    };
    let rows = (if tei {
        Some(value)
    } else {
        value.get("results")
    })
    .and_then(Value::as_array)
    .ok_or_else(fail)?;
    let mut scores = vec![None; count];
    for row in rows {
        let index = row
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|index| usize::try_from(index).ok())
            .filter(|index| *index < count)
            .ok_or_else(fail)?;
        let score = row
            .get(if tei { "score" } else { "relevance_score" })
            .and_then(Value::as_f64)
            .filter(|score| score.is_finite() && (0.0..=1.0).contains(score))
            .ok_or_else(fail)? as f32;
        if scores[index].replace(score).is_some() {
            return Err(fail());
        }
    }
    scores
        .into_iter()
        .map(|score| score.ok_or_else(fail))
        .collect()
}

#[cfg(any(test, feature = "test-support"))]
#[path = "remote_fixture.rs"]
#[doc(hidden)]
pub mod remote_fixture;

#[cfg(test)]
pub(crate) mod tests {
    use super::remote_fixture::*;
    use super::*;

    #[test]
    fn nothing_is_sent_once_the_blocked_paths_changed() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let reranker = RemoteReranker::new(&endpoint, "m".into(), None, None, None).unwrap();
        let _only_while = aft_base::read_deny::send_only_while(|| false);
        let refused = reranker.score(
            "question",
            &[RerankDoc { text: "file text" }],
            Instant::now() + Duration::from_secs(5),
        );
        assert!(
            matches!(&refused, Err(RerankError::Unavailable(reason)) if reason == aft_base::read_deny::NOT_SENT),
            "{refused:?}"
        );
        assert!(listener.accept().is_err(), "the server got a connection");
    }

    #[test]
    fn config_provider_env_builds_a_sensitive_rerank_bearer() {
        let _lock = aft_base::test_env::process_env_lock();
        std::env::set_var("AFT_RERANK_CONFIG_TEST_KEY", "rerank-fixture-key");
        let reference: aft_base::config::ApiKeyReference =
            serde_json::from_str(r#""{env:AFT_RERANK_CONFIG_TEST_KEY}""#).unwrap();
        let header = environment_bearer(reference.environment_variable().unwrap());
        std::env::remove_var("AFT_RERANK_CONFIG_TEST_KEY");
        let header = header.unwrap();
        assert!(header.is_sensitive());
        assert_eq!(header.as_bytes(), b"Bearer rerank-fixture-key");
    }

    pub(crate) fn paid_rerank_fixture(
        fixture_url: String,
        model: &str,
        api_key_env: Option<String>,
        api_key: Option<&VaultApiKey>,
    ) -> RemoteReranker {
        // Keep the configured provider's metadata, but send HTTP only to the fixture.
        let mut backend = RemoteReranker::new(
            "https://api.voyageai.com/v1",
            model.into(),
            api_key_env,
            api_key,
            None,
        )
        .unwrap();
        backend.endpoint = fixture_url;
        backend
    }

    #[test]
    fn spend_usage_rerank_reports_provider_tokens_and_skips_local_and_tei() {
        aft_base::spend_usage::testing::with_recorder(|recorder| {
            let (endpoint, server) = serve(
                r#"{"results":[{"index":0,"relevance_score":0.6}],"usage":{"total_tokens":42}}"#,
                200,
                Duration::ZERO,
            );
            let backend = paid_rerank_fixture(endpoint, "configured-model", None, None);
            let _owner = spend_usage::enter_owner(spend_usage::Owner {
                agent_id: Some("fixture-agent".into()),
                project_id: None,
            });
            assert_eq!(
                backend
                    .score(
                        "q",
                        &[RerankDoc { text: "a" }],
                        Instant::now() + Duration::from_secs(5)
                    )
                    .unwrap(),
                vec![0.6]
            );
            server.join().unwrap();
            let body: Value = serde_json::from_slice(&recorder.pop_body().unwrap()).unwrap();
            let params = &body["params"];
            assert_eq!(params["work_class"], "rerank");
            assert_eq!(params["provider"], "voyage");
            assert_eq!(params["model"], "configured-model");
            assert_eq!(params["owner"], json!({"agent_id":"fixture-agent"}));
            assert_eq!(params["measurements"][0]["quantity_units"], 42);
            assert!(params.get("account_ref").is_none());
            assert!(params.get("auth_selection").is_none());
            remote_http_reorders_indices_and_sends_full_batch();
            remote_tei_http_adapter();
            assert!(recorder.pop_body().is_none());
        });
    }

    #[test]
    fn spend_usage_rerank_refusal_and_unanswered_request_are_distinct() {
        aft_base::spend_usage::testing::with_recorder(|recorder| {
            remote_http_refusal_and_deadline();
            let body: Value = serde_json::from_slice(&recorder.pop_body().unwrap()).unwrap();
            let measurement = &body["params"]["measurements"][0];
            assert!(measurement.get("quantity_units").is_none());
            assert!(measurement.get("quantity_exponent").is_none());
            assert!(recorder.pop_body().is_none());
        });
    }

    #[test]
    fn remote_rerank_uses_the_cortexkit_semantic_provider_vault() {
        use aft_base::config::{Config, RerankBackendKind, RerankConfig};
        use aft_base::provider_vault::{ProviderVault, VaultCredential, VaultFuture, VaultSource};
        use std::sync::Arc;

        const KEY: &str = "fixture-rerank-key-from-vault";

        struct Stub;
        impl VaultSource for Stub {
            fn read_key<'a>(&'a self, id: &'a str) -> VaultFuture<'a, VaultCredential> {
                Box::pin(async move {
                    assert_eq!(id, "apikey:example");
                    VaultCredential::from_payload(KEY.as_bytes(), 1)
                })
            }
            fn report_auth_failure<'a>(&'a self, _: &'a str, _: u64) -> VaultFuture<'a, ()> {
                Box::pin(async { panic!("a successful request cannot report auth failure") })
            }
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let vault = ProviderVault::new(Arc::new(Stub), runtime.handle().clone());
        let mut config = Config::default();
        config.search.rerank = Some(RerankConfig {
            backend: Some(RerankBackendKind::Remote),
            api_key: Some(serde_json::from_str(r#""{vault:apikey:example}""#).unwrap()),
            ..RerankConfig::default()
        });
        config.attach_provider_vault(Some(&vault));
        let reference = config
            .search
            .rerank
            .as_ref()
            .unwrap()
            .api_key
            .as_ref()
            .and_then(aft_base::config::ApiKeyReference::vault)
            .unwrap();
        let key = reference.held().unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while key.upgrade().unwrap().current().is_none() {
            assert!(Instant::now() < deadline, "rerank key was not prefetched");
            std::thread::sleep(Duration::from_millis(5));
        }
        let (endpoint, server) = serve_with_auth(
            r#"{"results":[{"index":0,"relevance_score":0.6}]}"#,
            200,
            Duration::ZERO,
            Some("Bearer fixture-rerank-key-from-vault"),
        );
        let backend = paid_rerank_fixture(
            endpoint,
            "test-model",
            Some("AFT_RERANK_TEST_UNSET_ENV_NAME_09F61".into()),
            Some(reference),
        );
        assert!(!format!("{backend:?}").contains(KEY));
        aft_base::spend_usage::testing::with_recorder(|recorder| {
            assert_eq!(
                backend
                    .score(
                        "q",
                        &[RerankDoc { text: "a" }],
                        Instant::now() + Duration::from_secs(5)
                    )
                    .unwrap(),
                vec![0.6]
            );
            let body: Value = serde_json::from_slice(&recorder.pop_body().unwrap()).unwrap();
            assert_eq!(body["params"]["account_ref"], "apikey:example");
            assert_eq!(body["params"]["auth_selection"], "apikey:example");
            assert!(!body.to_string().contains(KEY));
        });
        server.join().unwrap();
    }

    #[test]
    fn remote_http_reorders_indices_and_sends_full_batch() {
        let (endpoint, server) = serve(
            r#"{"results":[{"index":1,"relevance_score":0.8},{"index":0,"relevance_score":0.2}]}"#,
            200,
            Duration::ZERO,
        );
        let backend = RemoteReranker::new(&endpoint, "model".into(), None, None, Some(2)).unwrap();
        let scores = backend
            .score(
                "query",
                &[RerankDoc { text: "a" }, RerankDoc { text: "b" }],
                Instant::now() + Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(scores, vec![0.2, 0.8]);
        assert_eq!(
            server.join().unwrap(),
            json!({"model":"model","query":"query","documents":["a","b"],"top_n":2})
        );
    }
    #[test]
    fn remote_tei_http_adapter() {
        let (endpoint, server) = serve(r#"[{"index":0,"score":0.6}]"#, 200, Duration::ZERO);
        let mut backend = RemoteReranker::new(
            "tei+https://tei.example.com",
            "unused".into(),
            None,
            None,
            None,
        )
        .unwrap();
        backend.endpoint = endpoint;
        assert_eq!(
            backend
                .score(
                    "q",
                    &[RerankDoc { text: "a" }],
                    Instant::now() + Duration::from_secs(2)
                )
                .unwrap(),
            vec![0.6]
        );
        assert_eq!(server.join().unwrap(), json!({"query":"q","texts":["a"]}));
    }
    #[test]
    fn remote_http_refusal_and_deadline() {
        // The refusal case gets a generous deadline: it checks how a 401 is
        // classified, and a loaded runner can take longer than 100 ms to
        // answer, which would turn it into a timeout. Only the slow-reply case
        // tests the deadline itself.
        for (status, delay, deadline) in [
            (401, Duration::ZERO, Duration::from_secs(10)),
            (200, Duration::from_millis(150), Duration::from_millis(100)),
        ] {
            let (endpoint, server) = serve("{}", status, delay);
            let backend = paid_rerank_fixture(endpoint, "m", None, None);
            let error = backend
                .score("q", &[RerankDoc { text: "a" }], Instant::now() + deadline)
                .unwrap_err();
            if status == 401 {
                assert!(matches!(error, RerankError::Refused(_)));
            } else {
                assert!(matches!(error, RerankError::Timeout));
            }
            server.join().unwrap();
        }
    }
    #[test]
    fn remote_configuration_limits_and_missing_credentials_do_not_connect() {
        let backend = RemoteReranker::new(
            "http://127.0.0.1:1",
            "m".into(),
            Some("AFT_RERANK_TEST_UNSET_KEY_04E05A91".into()),
            None,
            Some(1),
        )
        .unwrap();
        assert_eq!(backend.max_batch(), 1);
        assert_eq!(backend.fingerprint().backend, "remote");
        assert_eq!(backend.fingerprint().model, "m");
        assert!(matches!(
            backend.score(
                "q",
                &[RerankDoc { text: "a" }, RerankDoc { text: "b" }],
                Instant::now() + Duration::from_secs(1)
            ),
            Err(RerankError::Refused(_))
        ));
        assert!(
            matches!(backend.score("q", &[RerankDoc{text:"a"}], Instant::now()+Duration::from_secs(1)), Err(RerankError::Unavailable(message)) if message.contains("environment variable is unset"))
        );
        assert_eq!(
            RemoteReranker::new("http://127.0.0.1:1", "m".into(), None, None, None)
                .unwrap()
                .max_batch(),
            20
        );
        for endpoint in [
            "file:///tmp/model",
            "http://user:secret@localhost",
            "http://localhost?api_key=secret",
        ] {
            assert!(matches!(
                RemoteReranker::new(endpoint, "m".into(), None, None, None),
                Err(RerankError::Refused(_))
            ));
        }
    }

    #[test]
    fn remote_rejects_incomplete_duplicate_and_invalid_scores() {
        for value in [
            json!({"results":[]}),
            json!({"results":[{"index":0,"relevance_score":2}]}),
            json!({"results":[{"index":1,"relevance_score":0.5}]}),
            json!({"results":[{"index":0,"relevance_score":0.5},{"index":0,"relevance_score":0.5}]}),
        ] {
            assert!(matches!(
                parse_scores(&value, 1, false),
                Err(RerankError::Failed(_))
            ));
        }
    }
}
