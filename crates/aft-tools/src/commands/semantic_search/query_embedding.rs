//! Reuse or construct a query embedder for the index being searched.

use super::{telemetry, try_read_with_budget, INTERACTIVE_ARTIFACT_READ_BUDGET};
use super::{waits, AppContext, EmbeddingModel, QueryBudget};
use crate::commands::data_search::{DataMeaning, MeaningIndex};
use crate::config::SemanticBackend;
use crate::semantic_index::SemanticIndexFingerprint;
use crate::synapse_embed::SynapseIdentity;

#[cfg(test)]
#[path = "query_embedding_tests.rs"]
mod tests;

thread_local! {
    /// A query vector the caller already computed for one query text; see
    /// [`with_precomputed_query_vector`].
    static PRECOMPUTED_QUERY_VECTOR: std::cell::RefCell<Option<(String, Vec<f32>)>> =
        const { std::cell::RefCell::new(None) };
}

/// Restores the previous precomputed query vector when dropped, so a panic in
/// the search cannot leave a stale vector on the thread.
struct PrecomputedQueryVectorGuard(Option<(String, Vec<f32>)>);

impl Drop for PrecomputedQueryVectorGuard {
    fn drop(&mut self) {
        let previous = self.0.take();
        PRECOMPUTED_QUERY_VECTOR.with(|slot| *slot.borrow_mut() = previous);
    }
}

/// Runs `run` with `vector` standing in for the embedding of `query` on this
/// thread: a search of exactly that query text uses the vector instead of
/// asking the context's model. Everything after the embedding is unchanged, so
/// when the vector comes from the same model and query text, the answer is
/// byte-identical to the normal path. A multi-repository parent folder uses
/// this to embed a query once and search its child repositories in parallel.
/// An index with a Synapse default-model pin still uses its own embedder.
pub fn with_precomputed_query_vector<R>(
    query: &str,
    vector: Vec<f32>,
    run: impl FnOnce() -> R,
) -> R {
    let previous =
        PRECOMPUTED_QUERY_VECTOR.with(|slot| slot.borrow_mut().replace((query.to_owned(), vector)));
    let _restore = PrecomputedQueryVectorGuard(previous);
    run()
}

fn precomputed_query_vector(query: &str) -> Option<Vec<f32>> {
    PRECOMPUTED_QUERY_VECTOR.with(|slot| {
        slot.borrow()
            .as_ref()
            .filter(|(text, _)| text == query)
            .map(|(_, vector)| vector.clone())
    })
}

#[derive(Default)]
pub(super) struct QueryProducer {
    pub pin: Option<SynapseIdentity>,
    pub fastembed: bool,
}

impl QueryProducer {
    pub fn of(fingerprint: Option<&SemanticIndexFingerprint>) -> Self {
        Self {
            pin: fingerprint.and_then(SemanticIndexFingerprint::synapse_default_pin),
            fastembed: fingerprint.is_some_and(|fp| fp.backend == "fastembed"),
        }
    }
}

/// Embed for the producer on the same snapshot that search will read.
pub(super) fn embed_query_for_data(
    query: &str,
    ctx: &AppContext,
    meaning: &DataMeaning,
) -> Result<Vec<f32>, String> {
    let _cost = telemetry::CostPhase::start("embedding");
    let producer = QueryProducer {
        pin: meaning.synapse_default_pin().cloned(),
        fastembed: meaning.uses_fastembed(),
    };
    embed_query_for_dimension(
        query,
        ctx,
        MeaningIndex::Data(meaning).dimension(),
        producer,
    )
}

pub(super) fn embed_query(query: &str, ctx: &AppContext) -> Result<Vec<f32>, String> {
    let _cost = telemetry::CostPhase::start("embedding");
    #[cfg(any(debug_assertions, feature = "test-timing-hooks"))]
    crate::semantic_index::observe_query_embedding_phase("embed_query_entry");
    let (dimension, producer) = {
        let index = try_read_with_budget(ctx.semantic_index(), INTERACTIVE_ARTIFACT_READ_BUDGET)
            .ok_or_else(|| {
                format!(
                    "semantic index remained busy beyond {}ms",
                    INTERACTIVE_ARTIFACT_READ_BUDGET.as_millis()
                )
            })?;
        index.as_ref().map_or_else(
            || (None, QueryProducer::default()),
            |index| {
                (
                    MeaningIndex::Snapshot(index).dimension(),
                    QueryProducer::of(index.fingerprint()),
                )
            },
        )
    };
    embed_query_for_dimension(query, ctx, dimension, producer)
}

pub(super) fn embed_query_for_dimension(
    query: &str,
    ctx: &AppContext,
    index_dimension: Option<usize>,
    producer: QueryProducer,
) -> Result<Vec<f32>, String> {
    let semantic_config = ctx.config().semantic.clone();
    let pin = producer.pin.as_ref();
    let builtin_code = producer.fastembed
        && semantic_config.backend == SemanticBackend::Synapse
        && semantic_config.synapse_builtin_fallback
        && semantic_config.model.is_empty();
    // A vector prepared for another root has no proof it used this plane's
    // Synapse pin or the built-in embedder that replaced Synapse here.
    if pin.is_none() && !builtin_code {
        if let Some(query_vector) = precomputed_query_vector(query) {
            check_query_dimension(&query_vector, index_dimension)?;
            return Ok(query_vector);
        }
    }
    let query_budget = QueryBudget::from_config(&semantic_config);
    let needs_model = |model: Option<&EmbeddingModel>| {
        model.is_none_or(|model| {
            !model.uses_api_key_reference(semantic_config.api_key.as_ref())
                || pin.is_some_and(|pin| !model.uses_synapse_default_pin(pin))
                || (builtin_code && model.backend() != SemanticBackend::Fastembed)
        })
    };
    let mut unused_model = None;
    let mut model_ref = waits::timed(waits::SearchWait::ModelLock, || {
        ctx.semantic_embedding_model().lock()
    });
    #[cfg(any(debug_assertions, feature = "test-timing-hooks"))]
    crate::semantic_index::observe_query_embedding_phase("model_mutex_first_acquired");

    if needs_model(model_ref.as_ref()) {
        drop(model_ref);

        #[cfg(any(debug_assertions, feature = "test-timing-hooks"))]
        crate::semantic_index::observe_query_embedding_phase("model_construction_start");
        // Building the query model (loading it, or reaching the backend) is
        // part of the first query's embedding wait.
        let constructed_model = waits::timed(waits::SearchWait::Embed, || {
            if builtin_code {
                EmbeddingModel::from_builtin_code_model_for_query(&semantic_config)
            } else {
                EmbeddingModel::from_config_for_pinned_query(&semantic_config, pin)
            }
        });
        #[cfg(any(debug_assertions, feature = "test-timing-hooks"))]
        crate::semantic_index::observe_query_embedding_phase("model_construction_end");
        let constructed_model = constructed_model?;

        model_ref = waits::timed(waits::SearchWait::ModelLock, || {
            ctx.semantic_embedding_model().lock()
        });
        #[cfg(any(debug_assertions, feature = "test-timing-hooks"))]
        crate::semantic_index::observe_query_embedding_phase("model_mutex_second_acquired");
        if needs_model(model_ref.as_ref()) {
            unused_model = model_ref.replace(constructed_model);
        } else {
            unused_model = Some(constructed_model);
        }
    }

    let model = model_ref
        .as_mut()
        .ok_or_else(|| "embedding model was not initialized".to_string())?;
    // Cached queries should not wait behind another query's backend round trip.
    let mut query_model = model.share_for_query(&semantic_config.query_instruction);
    drop(model_ref);
    drop(unused_model);
    let known_dimension = query_model.known_dimension();
    // Preserve the backend's timeout marker for `classify_embed_query_error`.
    let query_vector = waits::timed(waits::SearchWait::Embed, || {
        query_model.embed_query_cached(query, query_budget)
    })
    .map_err(|error| format!("failed to embed query: {error}"))?;
    check_query_dimension(&query_vector, index_dimension)
        .inspect_err(|_| query_model.discard_rejected_query(query, &query_vector))?;
    // Update the installed model after accepting the backend's dimension.
    if query_model.known_dimension() != known_dimension {
        if let Some(model) = waits::timed(waits::SearchWait::ModelLock, || {
            ctx.semantic_embedding_model().lock()
        })
        .as_mut()
        {
            model.adopt_query_dimension(&query_model);
        }
    }

    Ok(query_vector)
}

fn check_query_dimension(
    query_vector: &[f32],
    index_dimension: Option<usize>,
) -> Result<(), String> {
    if let Some(index_dimension) = index_dimension {
        if index_dimension != query_vector.len() {
            return Err(format!(
                "semantic embedding dimension mismatch: query backend returned {}, index expects {}. Rebuild the semantic index for the active backend/model.",
                query_vector.len(),
                index_dimension
            ));
        }
    }

    Ok(())
}
