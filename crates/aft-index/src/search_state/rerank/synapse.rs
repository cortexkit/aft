//! Synapse reranking discovers and fixes its model pin when connecting, off the
//! search path. `fingerprint()` is a no-I/O read and never changes for a backend
//! instance, so paging can safely memoize outcomes under that identity.

use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde_json::{json, Value};

use super::{RerankBackend, RerankDoc, RerankError, RerankFingerprint};
use crate::config::SemanticBackendConfig;
use crate::synapse_embed::{is_code_model, SynapseEmbeddingError, SynapseRerankTransport};

// Synapse budgets 8,192 gte-modernbert tokens per call, including three
// special tokens per query/candidate pair.
const MAX_CALL_TOKENS: usize = 8_192;
const PAIR_SPECIAL_TOKENS: usize = 3;

pub struct SynapseReranker {
    requested_model: String,
    fingerprint: RerankFingerprint,
    max_queue_ms: u64,
    document_candidates: bool,
    transport: Mutex<SynapseRerankTransport>,
    pin_refused: AtomicBool,
}

pub(super) enum DiscoveryError {
    Absent(String),
    Fault(RerankError),
}

impl From<RerankError> for DiscoveryError {
    fn from(error: RerankError) -> Self {
        Self::Fault(error)
    }
}

impl SynapseReranker {
    /// The embedding configuration supplies only the daemon connection and route identity.
    /// The rerank model and its pin are independent of the embedding model.
    pub fn connect(
        config: &SemanticBackendConfig,
        model: String,
        required_fingerprint: Option<String>,
        max_queue_ms: u64,
        under_subc: bool,
        deadline: Instant,
    ) -> Result<Self, RerankError> {
        Self::discover(
            config,
            model,
            required_fingerprint,
            max_queue_ms,
            under_subc,
            deadline,
        )
        .map_err(|error| match error {
            DiscoveryError::Absent(reason) => RerankError::Unavailable(reason),
            DiscoveryError::Fault(error) => error,
        })
    }

    pub(super) fn discover(
        config: &SemanticBackendConfig,
        model: String,
        required_fingerprint: Option<String>,
        max_queue_ms: u64,
        under_subc: bool,
        deadline: Instant,
    ) -> Result<Self, DiscoveryError> {
        Self::discover_for(
            config,
            model,
            required_fingerprint,
            max_queue_ms,
            under_subc,
            deadline,
            false,
        )
    }

    pub(crate) fn for_documents(config: &SemanticBackendConfig, deadline: Instant) -> Option<Self> {
        Self::discover_for(config, String::new(), None, 100, true, deadline, true).ok()
    }

    fn discover_for(
        config: &SemanticBackendConfig,
        model: String,
        required_fingerprint: Option<String>,
        max_queue_ms: u64,
        under_subc: bool,
        deadline: Instant,
        documents: bool,
    ) -> Result<Self, DiscoveryError> {
        if !under_subc {
            return Err(RerankError::Unavailable(
                "Synapse reranking is daemon-only; run AFT under subc with Synapse registered"
                    .into(),
            )
            .into());
        }
        if required_fingerprint
            .as_ref()
            .is_some_and(|pin| pin.trim().is_empty())
        {
            return Err(RerankError::Refused(
                "Synapse reranking requires a non-empty explicit fingerprint when provided".into(),
            )
            .into());
        }
        let model = model.trim().to_owned();
        let mut transport = SynapseRerankTransport::new(config).map_err(transport_error)?;
        let fingerprint = match required_fingerprint {
            Some(pin) => RerankFingerprint {
                backend: "synapse",
                model: model.clone(),
                revision: pin,
            },
            None => {
                let response = transport.call("models.list", json!({}), deadline).map_err(
                    |error| match error {
                        SynapseEmbeddingError::Off(off) => {
                            DiscoveryError::Absent(off.reason().into())
                        }
                        other => transport_error(other).into(),
                    },
                )?;
                if documents {
                    let rows = model_rows(&response)?;
                    let select = |catalog: &[Value]| {
                        crate::document_models::select(rows, "rerank", false, |row| {
                            crate::synapse_embed::model_is_servable(row)
                                && crate::document_models::reranks_without_language_hint(
                                    row, catalog,
                                )
                        })
                        .ok_or_else(|| DiscoveryError::Absent(MODEL_REQUIRED.into()))
                    };
                    let mut row = select(&[])?;
                    if row.get("languages").is_none() {
                        // Synapse can declare languages in its catalogue even
                        // when the active model row omits them.
                        if let Ok(catalog) = transport.call(
                            "models.catalog",
                            json!({"task":"rerank", "runnable_here":true}),
                            deadline,
                        ) {
                            if let Ok(catalog_rows) = model_rows(&catalog) {
                                row = select(catalog_rows)?;
                            }
                        }
                    }
                    row_fingerprint(row)?
                } else {
                    discover_pin(&response, &model)?
                }
            }
        };
        Ok(Self {
            requested_model: if documents {
                fingerprint.model.clone()
            } else {
                model
            },
            fingerprint,
            max_queue_ms,
            document_candidates: documents,
            transport: Mutex::new(transport),
            pin_refused: AtomicBool::new(false),
        })
    }
}

fn reranker_id(entry: &Value) -> Option<&str> {
    entry
        .get("model_id")
        .or_else(|| entry.get("model"))
        .and_then(Value::as_str)
}

/// The reason there is no reranker when Synapse marks no default for it, as
/// on a computer without any model.
pub const MODEL_REQUIRED: &str = "synapse rerank model is required";

fn model_rows(response: &Value) -> Result<&[Value], DiscoveryError> {
    let envelope = response.get("result").unwrap_or(response);
    envelope
        .get("models")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| RerankError::Failed("Synapse models.list omitted models".into()).into())
}

fn discover_pin(response: &Value, model: &str) -> Result<RerankFingerprint, DiscoveryError> {
    let entries = model_rows(response)?;
    let entry = if model.is_empty() {
        let mut defaults = entries.iter().filter(|entry| {
            entry.get("default_for_task").and_then(Value::as_str) == Some("rerank")
        });
        let default = defaults.next();
        if defaults.next().is_some() {
            return Err(RerankError::Failed(
                "models.list marked multiple default reranking models".into(),
            )
            .into());
        }
        default
            .filter(|entry| is_code_model(entry, "rerank"))
            .or_else(|| {
                entries
                    .iter()
                    .filter(|entry| is_code_model(entry, "rerank"))
                    .min_by_key(|entry| reranker_id(entry))
            })
            .ok_or_else(|| DiscoveryError::Absent(MODEL_REQUIRED.into()))?
    } else {
        entries
            .iter()
            .find(|entry| reranker_id(entry) == Some(model))
            .ok_or_else(|| {
                DiscoveryError::Absent(format!("Synapse does not serve reranker {model}"))
            })?
    };
    row_fingerprint(entry)
}

fn row_fingerprint(entry: &Value) -> Result<RerankFingerprint, DiscoveryError> {
    let model = reranker_id(entry)
        .ok_or_else(|| RerankError::Failed("Synapse reranker has no model id".into()))?;
    let revision = entry
        .get("fingerprint")
        .and_then(Value::as_str)
        .or_else(|| {
            entry
                .get("fingerprints")
                .and_then(Value::as_array)
                .and_then(|values| values.first())
                .and_then(Value::as_str)
        })
        .filter(|pin| !pin.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| RerankError::Failed("Synapse reranker has no fingerprint".into()))?;
    Ok(RerankFingerprint {
        backend: "synapse",
        model: model.into(),
        revision,
    })
}

impl RerankBackend for SynapseReranker {
    fn fingerprint(&self) -> RerankFingerprint {
        self.fingerprint.clone()
    }
    fn needs_rebuild(&self) -> bool {
        self.pin_refused.load(Ordering::Relaxed)
    }
    fn max_batch(&self) -> usize {
        20
    }
    fn score(
        &self,
        query: &str,
        docs: &[RerankDoc<'_>],
        deadline: Instant,
    ) -> Result<Vec<f32>, RerankError> {
        if docs.len() > self.max_batch() {
            return Err(RerankError::Refused(
                "Synapse interactive reranking accepts at most 20 candidates".into(),
            ));
        }
        if docs.is_empty() {
            return Ok(Vec::new());
        }
        // Never wait behind another request beyond this call's deadline.
        let mut transport = self
            .transport
            .try_lock_until(deadline)
            .ok_or(RerankError::Timeout)?;
        let pin = &self.fingerprint.revision;
        score_via_with(
            &self.requested_model,
            pin,
            self.max_queue_ms,
            query,
            docs,
            deadline,
            self.document_candidates,
            |params| {
                if !aft_base::read_deny::may_send() {
                    return Err(RerankError::Unavailable(
                        aft_base::read_deny::NOT_SENT.into(),
                    ));
                }
                let reply = transport
                    .call("rerank.score", params, deadline)
                    .map_err(transport_error)?;
                if matches!(
                    refusal_code(&reply),
                    Some("substitution_rejected" | "model_not_installed")
                ) {
                    self.pin_refused.store(true, Ordering::Relaxed);
                }
                Ok(reply)
            },
        )
    }
}

fn transport_error(error: SynapseEmbeddingError) -> RerankError {
    match error {
        SynapseEmbeddingError::Timeout(_) => RerankError::Timeout,
        SynapseEmbeddingError::InvalidEnvelope(message) => RerankError::Failed(message),
        other => RerankError::Unavailable(other.to_string()),
    }
}

fn estimated_tokens(bytes: usize) -> usize {
    // Code runs about 2.5–3 bytes per token with Synapse's gte-modernbert
    // tokenizer. Use the denser end (2.5) and round up.
    (bytes * 2).div_ceil(5)
}

fn fits_token_budget(lengths: impl IntoIterator<Item = usize>, budget: usize) -> bool {
    lengths
        .into_iter()
        .try_fold(budget, |left, bytes| {
            left.checked_sub(estimated_tokens(bytes))
        })
        .is_some()
}

fn fit_candidates<'a>(query: &str, docs: &[RerankDoc<'a>]) -> Result<Vec<&'a str>, RerankError> {
    let over_budget = || {
        RerankError::Refused(format!(
            "Synapse rerank query and candidate headers exceed {MAX_CALL_TOKENS} estimated tokens"
        ))
    };
    let pair_overhead = estimated_tokens(query.len()) + PAIR_SPECIAL_TOKENS;
    let candidate_budget = MAX_CALL_TOKENS
        .checked_sub(pair_overhead.saturating_mul(docs.len()))
        .ok_or_else(over_budget)?;
    let texts = || docs.iter().map(|doc| doc.text);
    if fits_token_budget(texts().map(str::len), candidate_budget) {
        return Ok(texts().collect());
    }

    // Candidate text starts with path:line and name. The second newline
    // introduces the body; text with no second newline is all header.
    let header_ends = texts()
        .map(|text| {
            text.match_indices('\n')
                .nth(1)
                .map_or(text.len(), |(end, _)| end)
        })
        .collect::<Vec<_>>();
    if !fits_token_budget(header_ends.iter().copied(), candidate_budget) {
        // Refuse rather than send only a prefix and rank it against candidates
        // that received no score.
        return Err(over_budget());
    }

    let limited_lengths = |body_bytes: usize| {
        texts()
            .zip(&header_ends)
            .map(move |(text, &header)| header + body_bytes.min(text.len() - header))
    };
    // Find the largest common body allowance that fits. Zero fits (headers
    // only); the longest body does not (every candidate would be unchanged).
    let mut low = 0;
    let mut high = texts()
        .zip(&header_ends)
        .map(|(text, &header)| text.len() - header)
        .max()
        .unwrap_or(0);
    while high - low > 1 {
        let mid = low + (high - low) / 2;
        if fits_token_budget(limited_lengths(mid), candidate_budget) {
            low = mid;
        } else {
            high = mid;
        }
    }
    Ok(texts()
        .zip(limited_lengths(low))
        .map(|(text, end)| &text[..text.floor_char_boundary(end)])
        .collect())
}

#[cfg(test)]
fn score_via(
    model: &str,
    pin: &str,
    max_queue_ms: u64,
    query: &str,
    docs: &[RerankDoc<'_>],
    deadline: Instant,
    call: impl FnOnce(Value) -> Result<Value, RerankError>,
) -> Result<Vec<f32>, RerankError> {
    score_via_with(model, pin, max_queue_ms, query, docs, deadline, false, call)
}

#[allow(clippy::too_many_arguments)]
fn score_via_with(
    model: &str,
    pin: &str,
    max_queue_ms: u64,
    query: &str,
    docs: &[RerankDoc<'_>],
    deadline: Instant,
    document_candidates: bool,
    call: impl FnOnce(Value) -> Result<Value, RerankError>,
) -> Result<Vec<f32>, RerankError> {
    if docs.len() > 20 {
        return Err(RerankError::Refused(
            "Synapse interactive reranking accepts at most 20 candidates".into(),
        ));
    }
    if docs.is_empty() {
        return Ok(Vec::new());
    }
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .ok_or(RerankError::Timeout)?;
    let deadline_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
    if deadline_ms == 0 {
        return Err(RerankError::Timeout);
    }
    let candidates = if document_candidates {
        // The document planner has already chosen a window and request size.
        // Don't shorten the passages again before sending them to the model.
        docs.iter().map(|doc| doc.text).collect()
    } else {
        fit_candidates(query, docs)?
    };
    let mut params = json!({"query":query, "candidates":candidates, "required_fingerprint":pin, "allow_equivalent":false, "accept_declared":false, "max_queue_ms":max_queue_ms.min(deadline_ms), "deadline_ms":deadline_ms});
    if !model.is_empty() {
        params["model"] = json!(model);
    }
    let response = call(params)?;
    parse_response(&response, pin, docs.len())
}

fn refusal_code(response: &Value) -> Option<&str> {
    let envelope = response.get("result").unwrap_or(response);
    envelope
        .get("error")
        .map(|error| error["code"].as_str().unwrap_or("unknown"))
        .or_else(|| envelope["code"].as_str())
}

fn parse_response(response: &Value, pin: &str, count: usize) -> Result<Vec<f32>, RerankError> {
    let envelope = response.get("result").unwrap_or(response);
    if let Some(code) = refusal_code(response) {
        return Err(match code {
            "deadline_exceeded" | "timeout" => RerankError::Timeout,
            "model_not_found" | "model_unavailable" | "not_certified" => {
                RerankError::Unavailable(format!("Synapse rerank {code}"))
            }
            _ => RerankError::Refused(format!("Synapse rerank {code}")),
        });
    }
    if envelope.get("fingerprint").and_then(Value::as_str) != Some(pin) {
        return Err(RerankError::Refused(format!(
            "Synapse rerank fingerprint changed: pinned {pin}, served {}",
            envelope
                .get("fingerprint")
                .and_then(Value::as_str)
                .unwrap_or("missing")
        )));
    }
    let scores = envelope
        .get("scores")
        .and_then(Value::as_array)
        .filter(|scores| scores.len() == count)
        .ok_or_else(|| {
            RerankError::Failed("Synapse rerank response omitted candidate scores".into())
        })?;
    // Synapse serves raw cross-encoder logits, not normalized relevance probabilities.
    scores
        .iter()
        .map(|score| {
            score
                .as_f64()
                .map(|score| score as f32)
                .filter(|score| score.is_finite())
                .ok_or_else(|| {
                    RerankError::Failed("Synapse rerank returned a non-finite score".into())
                })
        })
        .collect()
}

#[cfg(any(test, feature = "test-support"))]
#[path = "synapse_fixture.rs"]
#[doc(hidden)]
pub mod synapse_fixture;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::time::Duration;

    fn connect(
        config: &SemanticBackendConfig,
        model: String,
        pin: Option<String>,
        queue_ms: u64,
        under_subc: bool,
    ) -> Result<SynapseReranker, RerankError> {
        SynapseReranker::connect(
            config,
            model,
            pin,
            queue_ms,
            under_subc,
            Instant::now() + Duration::from_secs(2),
        )
    }

    use super::synapse_fixture::*;
    use crate::synapse_embed::pause_test_support::{
        legacy_models_list, models_list_code_sample, models_list_default_sample,
    };

    #[test]
    fn synapse_code_model_rerank_skips_text_only_unless_requested() {
        let mut sample = models_list_code_sample(true);
        let default = "gte-reranker-modernbert-base-metal";
        assert!(
            matches!(discover_pin(&sample, ""), Err(DiscoveryError::Absent(reason)) if reason == MODEL_REQUIRED)
        );
        assert!(matches!(discover_pin(&sample, default), Ok(pin) if pin.model == default));

        let rows = sample["result"]["models"].as_array_mut().unwrap();
        let mut code = rows[0].clone();
        let model = "code-reranker-fixture";
        code["model_id"] = json!(model);
        code["fingerprints"] = json!(["code-rerank-pin"]);
        code["suited_for"] = json!(["unknown-future-purpose", "code"]);
        code.as_object_mut().unwrap().remove("default_for_task");
        code.as_object_mut().unwrap().remove("serving_admission");
        code["self_check"]["state"] = json!("failed");
        rows.push(code);
        assert!(matches!(
            discover_pin(&sample, ""),
            Err(DiscoveryError::Absent(_))
        ));
        sample["result"]["models"][3]["self_check"]["state"] = json!("pending");
        assert!(
            matches!(discover_pin(&sample, ""), Ok(pin) if pin.model == model && pin.revision == "code-rerank-pin")
        );
    }

    #[test]
    fn synapse_default_reranking_uses_only_the_marked_pin() {
        let pin = "f6c27197647b9d6302971dcda763d23391d5c7e7d45e78606e826bdf0bac4c4d";
        for sample in ["both-tasks-marked", "one-pair-installed"] {
            let (_directory, path, server) = fake_daemon(
                vec![
                    Some(models_list_default_sample(sample)),
                    Some(json!({"result":{"fingerprint":pin,"scores":[2.0]}})),
                ],
                true,
            );
            let backend = connect(&config(path), String::new(), None, 100, true).unwrap();
            assert_eq!(
                backend.fingerprint().model,
                "gte-reranker-modernbert-base-metal"
            );
            assert_eq!(backend.fingerprint().revision, pin);
            assert_eq!(
                backend
                    .score(
                        "q",
                        &[RerankDoc { text: "a" }],
                        Instant::now() + Duration::from_secs(2)
                    )
                    .unwrap(),
                [2.0]
            );
            let requests = server.join().unwrap();
            assert_eq!(requests[1]["params"]["required_fingerprint"], pin);
            assert!(requests[1]["params"].get("model").is_none());
        }
    }

    #[test]
    fn synapse_default_reranking_without_rerank_mark_keeps_missing_model_error() {
        for catalog in [
            legacy_models_list(),
            models_list_default_sample("nothing-installed"),
        ] {
            let (_directory, path, server) = fake_daemon(vec![Some(catalog)], true);
            assert!(
                matches!(connect(&config(path), String::new(), None, 100, true),
                Err(error) if error.skip_reason() == "synapse rerank model is required")
            );
            assert_eq!(server.join().unwrap().len(), 1);
        }
    }

    #[test]
    fn synapse_explicit_pin_and_fingerprint_make_zero_transport_calls() {
        let (_directory, path, listener, _, _) = connection_fixture();
        let backend = connect(
            &config(path),
            "reranker".into(),
            Some("fp".into()),
            100,
            true,
        )
        .unwrap();
        assert_eq!(backend.fingerprint().revision, "fp");
        assert_eq!(backend.fingerprint().revision, "fp");
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
    }

    #[test]
    fn synapse_connect_refuses_failed_discovery_and_bounds_its_deadline() {
        let (_directory, path, server) =
            fake_daemon(vec![Some(json!({"result":{"models":[]}}))], true);
        assert!(matches!(
            connect(&config(path), "reranker".into(), None, 100, true),
            Err(RerankError::Unavailable(_))
        ));
        assert_eq!(server.join().unwrap().len(), 1);
        let (_directory, path, server) = fake_daemon(vec![None], true);
        assert!(matches!(
            SynapseReranker::connect(
                &config(path),
                "reranker".into(),
                None,
                100,
                true,
                Instant::now() + Duration::from_millis(200)
            ),
            Err(RerankError::Timeout)
        ));
        assert_eq!(server.join().unwrap().len(), 1);
    }

    fn spawn_score(
        backend: std::sync::Arc<SynapseReranker>,
    ) -> std::thread::JoinHandle<Result<Vec<f32>, RerankError>> {
        std::thread::spawn(move || {
            backend.score(
                "q",
                &[RerankDoc { text: "a" }],
                Instant::now() + Duration::from_secs(2),
            )
        })
    }

    #[test]
    fn synapse_concurrent_scores_wait_for_transport_and_both_succeed() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (_directory, path, server) = fake_daemon_gated(
            vec![
                Some(json!({"result":{"fingerprint":"fp","scores":[2.0]}})),
                Some(json!({"result":{"fingerprint":"fp","scores":[2.0]}})),
            ],
            true,
            Some((entered_tx, release_rx)),
        );
        let backend = std::sync::Arc::new(
            connect(
                &config(path),
                "reranker".into(),
                Some("fp".into()),
                100,
                true,
            )
            .unwrap(),
        );
        let first = spawn_score(backend.clone());
        entered_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        // Identity remains a cheap read while scoring is waiting on the daemon.
        assert_eq!(backend.fingerprint().revision, "fp");
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let second = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let result = backend.score(
                "q",
                &[RerankDoc { text: "a" }],
                Instant::now() + Duration::from_secs(2),
            );
            done_tx.send(result).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        let waiting = matches!(
            done_rx.recv_timeout(Duration::from_millis(50)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        );
        release_tx.send(()).unwrap();
        assert!(
            waiting,
            "second score must wait for the transport rather than skip reranking"
        );
        assert_eq!(first.join().unwrap().unwrap(), vec![2.0]);
        assert_eq!(
            done_rx
                .recv_timeout(Duration::from_secs(30))
                .unwrap()
                .unwrap(),
            vec![2.0]
        );
        second.join().unwrap();
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests
                .iter()
                .filter(|request| request["method"] == "models.list")
                .count(),
            0
        );
    }

    #[test]
    fn synapse_concurrent_score_times_out_at_its_lock_deadline() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (_directory, path, server) = fake_daemon_gated(
            vec![Some(json!({"result":{"fingerprint":"fp","scores":[2.0]}}))],
            true,
            Some((entered_tx, release_rx)),
        );
        let backend = std::sync::Arc::new(
            connect(
                &config(path),
                "reranker".into(),
                Some("fp".into()),
                100,
                true,
            )
            .unwrap(),
        );
        let first = spawn_score(backend.clone());
        entered_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        let started = Instant::now();
        let deadline = started + Duration::from_millis(50);
        let result = backend.score("q", &[RerankDoc { text: "a" }], deadline);
        let finished = Instant::now();
        release_tx.send(()).unwrap();
        assert!(matches!(result, Err(RerankError::Timeout)));
        assert!(
            finished >= deadline,
            "lock timeout must not fail before the caller's deadline"
        );
        assert!(
            finished < started + Duration::from_secs(1),
            "lock wait must stay bounded"
        );
        assert_eq!(first.join().unwrap().unwrap(), vec![2.0]);
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn synapse_transport_discovers_once_and_keeps_pin_after_model_change() {
        let models =
            |pin| json!({"result":{"models":[{"model_id":"reranker","fingerprints":[pin]}]}});
        let (_directory, path, server) = fake_daemon(
            vec![
                Some(models("fp-old")),
                Some(json!({"result":{"fingerprint":"fp-old","scores":[2.0]}})),
                Some(json!({"result":{"error":{"code":"substitution_rejected"}}})),
            ],
            true,
        );
        let mut config = config(path);
        config.timeout_ms = 30_000;
        config.query_timeout_ms = 30_000;
        let backend = SynapseReranker::connect(
            &config,
            "reranker".into(),
            None,
            100,
            true,
            Instant::now() + Duration::from_secs(30),
        )
        .unwrap();
        assert_eq!(backend.fingerprint().revision, "fp-old");
        assert_eq!(
            backend
                .score(
                    "q",
                    &[RerankDoc { text: "a" }],
                    Instant::now() + Duration::from_secs(30)
                )
                .unwrap(),
            vec![2.0]
        );
        let error = backend
            .score(
                "q",
                &[RerankDoc { text: "a" }],
                Instant::now() + Duration::from_secs(30),
            )
            .unwrap_err();
        assert!(
            matches!(error, RerankError::Refused(message) if message.contains("substitution_rejected"))
        );
        assert_eq!(backend.fingerprint().revision, "fp-old");
        assert!(backend.needs_rebuild());
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0]["method"], "models.list");
        assert_eq!(requests[1]["params"]["required_fingerprint"], "fp-old");
        assert_eq!(requests[2]["params"]["required_fingerprint"], "fp-old");
    }

    #[test]
    fn synapse_backend_refuses_bulk_before_scoring() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let backend = connect(
            &config(file.path().into()),
            "reranker".into(),
            Some("fp".into()),
            100,
            true,
        )
        .unwrap();
        let docs: Vec<_> = (0..21).map(|_| RerankDoc { text: "a" }).collect();
        assert!(matches!(
            backend.score("q", &docs, Instant::now() + Duration::from_secs(1)),
            Err(RerankError::Refused(_))
        ));
        assert_eq!(
            backend.score("q", &[], Instant::now()).unwrap(),
            Vec::<f32>::new()
        );
    }

    #[test]
    fn synapse_transport_times_out_without_retry() {
        let (_directory, path, server) = fake_daemon(vec![None], true);
        let backend = connect(
            &config(path),
            "reranker".into(),
            Some("fp".into()),
            100,
            true,
        )
        .unwrap();
        assert!(matches!(
            backend.score(
                "q",
                &[RerankDoc { text: "a" }],
                Instant::now() + Duration::from_millis(200)
            ),
            Err(RerankError::Timeout)
        ));
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn synapse_daemon_only_and_registration_status_are_clear() {
        assert!(
            matches!(connect(&config("/missing".into()), "r".into(), None, 100, false), Err(RerankError::Unavailable(message)) if message.contains("daemon-only"))
        );
        let (_directory, path, server) = fake_daemon(Vec::new(), false);
        let backend = connect(
            &config(path),
            "reranker".into(),
            Some("fp".into()),
            100,
            true,
        )
        .unwrap();
        assert!(
            matches!(backend.score("q", &[RerankDoc{text:"a"}], Instant::now()+Duration::from_secs(1)), Err(RerankError::Unavailable(message)) if message.contains("not registered"))
        );
        assert!(server.join().unwrap().is_empty());
    }

    #[test]
    fn synapse_fake_route_pins_identity_and_bounds_admission() {
        let scores = score_via(
            "reranker",
            "fp-a",
            5000,
            "q",
            &[RerankDoc { text: "a" }, RerankDoc { text: "b" }],
            Instant::now() + Duration::from_secs(1),
            |params| {
                assert_eq!(params["model"], "reranker");
                assert_eq!(params["query"], "q");
                assert_eq!(params["candidates"], json!(["a", "b"]));
                assert_eq!(params["required_fingerprint"], "fp-a");
                assert_eq!(params["allow_equivalent"], false);
                assert!(params["deadline_ms"].as_u64().unwrap() <= 1000);
                assert_eq!(params["max_queue_ms"], params["deadline_ms"]);
                Ok(json!({"result":{"fingerprint":"fp-a","scores":[-2.0,3.0]}}))
            },
        )
        .unwrap();
        assert_eq!(scores, vec![-2.0, 3.0]);
    }

    fn assert_wire_token_budget(query: &str, candidates: &[Value]) {
        let tokens = |text: &str| (text.len() as f64 / 2.5).ceil() as usize;
        let total: usize = candidates
            .iter()
            .map(|candidate| tokens(query) + tokens(candidate.as_str().unwrap()) + 3)
            .sum();
        assert!(total <= 8192, "wire request costs {total} estimated tokens");
    }

    #[test]
    fn synapse_trims_twenty_candidates_at_utf8_boundaries() {
        let query = "where is this helper";
        let headers: Vec<_> = (0..20)
            .map(|index| format!("src/mod{index:02}.rs:12\nload_value"))
            .collect();
        // The byte allowance ends one byte into the first é with these lengths.
        let body_prefix = format!("\n{}// x", "let n=0;\n".repeat(107));
        let texts: Vec<_> = headers
            .iter()
            .map(|header| format!("{header}{body_prefix}{}", "é".repeat(16)))
            .collect();
        let docs: Vec<_> = texts.iter().map(|text| RerankDoc { text }).collect();

        let scores = score_via(
            "reranker",
            "fp",
            100,
            query,
            &docs,
            Instant::now() + Duration::from_secs(1),
            |params| {
                let candidates = params["candidates"].as_array().unwrap();
                assert_eq!(candidates.len(), 20);
                assert_wire_token_budget(query, candidates);
                for (candidate, header) in candidates.iter().zip(headers) {
                    assert_eq!(candidate, &format!("{header}{body_prefix}"));
                }
                Ok(json!({"fingerprint":"fp","scores":vec![2.0; 20]}))
            },
        )
        .unwrap();
        assert_eq!(scores, vec![2.0; 20]);
    }

    #[test]
    fn synapse_sends_a_short_call_unchanged() {
        let text = "src/lib.rs:3\nparse\nlet π = 3;";
        score_via(
            "reranker",
            "fp",
            100,
            "where do we parse",
            &[RerankDoc { text }],
            Instant::now() + Duration::from_secs(1),
            |params| {
                assert_eq!(params["candidates"], json!([text]));
                Ok(json!({"fingerprint":"fp","scores":[2.0]}))
            },
        )
        .unwrap();
    }

    #[test]
    fn synapse_budgets_the_long_query_once_per_candidate() {
        let query = "why? ".repeat(200);
        let text = "f.rs:1\nf\nlet i = 0;";
        let docs: Vec<_> = (0..20).map(|_| RerankDoc { text }).collect();
        score_via(
            "reranker",
            "fp",
            100,
            &query,
            &docs,
            Instant::now() + Duration::from_secs(1),
            |params| {
                assert_eq!(params["query"], query);
                let candidates = params["candidates"].as_array().unwrap();
                assert_eq!(candidates.len(), 20);
                assert_wire_token_budget(&query, candidates);
                assert!(candidates
                    .iter()
                    .all(|candidate| candidate == "f.rs:1\nf\nlet i "));
                Ok(json!({"fingerprint":"fp","scores":vec![2.0; 20]}))
            },
        )
        .unwrap();
    }

    #[test]
    fn synapse_refuses_locally_when_the_query_and_headers_cannot_fit() {
        let query = "why? ".repeat(202);
        let docs: Vec<_> = (0..20).map(|_| RerankDoc { text: "f.rs:1\nf" }).collect();
        let error = score_via(
            "reranker",
            "fp",
            100,
            &query,
            &docs,
            Instant::now() + Duration::from_secs(1),
            |_| panic!("must not route when the query and headers do not fit"),
        )
        .unwrap_err();
        assert!(
            matches!(error, RerankError::Refused(message) if message.contains("query and candidate headers"))
        );
    }

    #[test]
    fn synapse_rejects_bulk_and_expired_requests_without_routing() {
        let docs: Vec<_> = (0..21).map(|_| RerankDoc { text: "a" }).collect();
        assert!(matches!(
            score_via(
                "m",
                "fp",
                100,
                "q",
                &docs,
                Instant::now() + Duration::from_secs(1),
                |_| panic!("must not route bulk")
            ),
            Err(RerankError::Refused(_))
        ));
        assert!(matches!(
            score_via("m", "fp", 100, "q", &docs[..1], Instant::now(), |_| panic!(
                "must not route expired call"
            )),
            Err(RerankError::Timeout)
        ));
    }
    #[test]
    fn synapse_rejects_changed_fingerprint_and_malformed_scores() {
        assert!(matches!(
            parse_response(&json!({"fingerprint":"foreign","scores":[1.0]}), "fp", 1),
            Err(RerankError::Refused(_))
        ));
        for scores in [json!([]), json!([1e100]), json!(["NaN"])] {
            assert!(matches!(
                parse_response(&json!({"fingerprint":"fp","scores":scores}), "fp", 1),
                Err(RerankError::Failed(_))
            ));
        }
    }
    #[test]
    fn synapse_error_envelopes_map_to_backend_errors() {
        assert!(matches!(
            parse_response(&json!({"error":{"code":"deadline_exceeded"}}), "fp", 1),
            Err(RerankError::Timeout)
        ));
        assert!(matches!(
            parse_response(&json!({"error":{"code":"model_not_found"}}), "fp", 1),
            Err(RerankError::Unavailable(_))
        ));
        assert!(matches!(
            parse_response(&json!({"error":{"code":"substitution_rejected"}}), "fp", 1),
            Err(RerankError::Refused(_))
        ));
    }
}
