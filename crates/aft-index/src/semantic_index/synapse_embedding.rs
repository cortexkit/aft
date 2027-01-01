use super::{
    set_http_build_metadata, BuildEmbeddingRowMetadata, EmbeddingRequestPolicy,
    SemanticEmbeddingEngine, SemanticEmbeddingModel, SynapseEmbeddingClient,
};
use std::sync::Mutex;
use std::time::Duration;

impl SemanticEmbeddingModel {
    pub(crate) fn uses_synapse(&self) -> bool {
        matches!(&self.engine, SemanticEmbeddingEngine::Synapse(_))
    }

    pub(crate) fn embed_fill(
        &mut self,
        texts: Vec<String>,
        can_wait: bool,
    ) -> Result<Vec<Vec<f32>>, String> {
        if can_wait && self.uses_synapse() {
            let mut budget = self.build_request_budget(texts.len());
            budget.can_wait = true;
            self.embed_texts(texts, EmbeddingRequestPolicy::Build(budget))
        } else {
            self.embed(texts)
        }
    }
}

pub(super) fn embed(
    client: &Mutex<SynapseEmbeddingClient>,
    texts: Vec<String>,
    policy: EmbeddingRequestPolicy,
    dimensions: &mut Option<usize>,
) -> Result<Vec<Vec<f32>>, String> {
    let mut client = client
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let vectors = match policy {
        EmbeddingRequestPolicy::Build(budget) => embed_build(&mut client, texts, budget.can_wait)?,
        EmbeddingRequestPolicy::Query(budget) => {
            let timeout = Duration::from_millis(budget.timeout_ms);
            texts
                .iter()
                .map(|text| client.embed_query(text, timeout))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?
        }
    };
    note_dimension(&vectors, dimensions);
    Ok(vectors)
}

fn note_dimension(vectors: &[Vec<f32>], dimensions: &mut Option<usize>) {
    *dimensions = vectors
        .iter()
        .find(|vector| !vector.is_empty())
        .map(Vec::len)
        .or(*dimensions);
}

fn embed_build(
    client: &mut SynapseEmbeddingClient,
    texts: Vec<String>,
    can_wait: bool,
) -> Result<Vec<Vec<f32>>, String> {
    let rows = client
        .embed_batch_rows(&texts, can_wait)
        .map_err(|error| error.to_string())?;
    // The fill already understands skipped rows from HTTP: keep the original
    // row positions and use the same metadata to publish each refusal.
    if rows.iter().any(Option::is_none) {
        crate::cold_build_limiter::progress::embedded(
            rows.iter().filter(|row| row.is_some()).count(),
        );
        let metadata = texts
            .into_iter()
            .zip(&rows)
            .map(|(embedded_text, row)| BuildEmbeddingRowMetadata {
                embedded_text,
                skipped_reason: row.is_none().then(|| {
                    "The embedding model stopped twice while processing this text.".into()
                }),
            })
            .collect();
        set_http_build_metadata(metadata);
    }
    Ok(rows.into_iter().map(Option::unwrap_or_default).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic_index::{execute_build_embedding_batch, BuildEmbeddingRow};
    use crate::synapse_embed::route_fixture::{Computer, Daemon, Reply};
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    #[test]
    fn synapse_build_bisects_a_page_that_takes_down_the_engine_and_skips_only_that_text() {
        let interrupted = Arc::new(Mutex::new(Vec::new()));
        let requests = interrupted.clone();
        let daemon = Daemon::with_computer(Arc::new(Mutex::new(Computer {
            replies: Some(Arc::new(move |request| {
                if request["method"] != "embed.batch" {
                    return None;
                }
                let items = request["params"]["items"].as_array().unwrap();
                if items.iter().any(|item| item["text"] == "bad text") {
                    let mut requests = requests.lock().unwrap();
                    requests.push(items.len());
                    if requests.len() == 1 {
                        return Some(Reply::Error(
                            json!({"code":"engine_crashed","message":"engine stopped",
                            "detail":{"class":"transient", "safe_to_retry_same_request":false}}),
                        ));
                    }
                    // The client is still connected to the service, but its
                    // already-sent request loses the engine's route.
                    return Some(Reply::EngineDisconnected);
                }
                let vectors = items
                    .iter()
                    .map(|item| {
                        json!({
                            "id":item["id"],"content_sha256":item["content_sha256"],
                            "vector":[item["text"].as_str().unwrap().len() as f32,1.0],
                        })
                    })
                    .collect::<Vec<_>>();
                Some(Reply::Response(
                    json!({"result":{"fingerprint":"pinned","table_epoch":1,"vectors":vectors}}),
                ))
            })),
            ..Computer::with_model()
        })));
        let config = daemon.config(0);
        let texts = ["one", "bad text", "three", "four"]
            .map(str::to_owned)
            .to_vec();
        // The real fill drops the client after any failed round and builds a
        // new client when it retries that round.
        let attempt = || {
            let mut client = SynapseEmbeddingClient::from_config(&config).unwrap();
            execute_build_embedding_batch(texts.clone(), &mut |texts| {
                embed_build(&mut client, texts, false)
            })
        };
        let rows = (0..5)
            .find_map(|_| attempt().ok())
            .expect("the fill should recover");
        assert_eq!(*interrupted.lock().unwrap(), [4, 4, 2, 2, 1, 1]);
        assert_eq!(rows.len(), texts.len());
        for (index, row) in rows.iter().enumerate() {
            match row {
                BuildEmbeddingRow::Skipped {
                    embedded_text,
                    reason,
                } => {
                    assert_eq!(index, 1);
                    assert_eq!(embedded_text, "bad text");
                    assert!(reason.contains("stopped twice"));
                }
                BuildEmbeddingRow::Embedded {
                    embedded_text,
                    vector,
                } => {
                    assert_ne!(index, 1);
                    assert_eq!(embedded_text, &texts[index]);
                    assert_eq!(vector, &[texts[index].len() as f32, 1.0]);
                }
            }
        }
        daemon.finish();
    }
}
