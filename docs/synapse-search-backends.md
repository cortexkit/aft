# Synapse embeddings and reranking

SubC is the daemon that hosts modules and routes requests to them. Synapse's
management surface is its named-operation API: `models.list` lists served models
and their fingerprints; `rerank.score` scores query/candidate pairs. A fingerprint
identifies a particular model artifact and execution configuration.

## Selecting Synapse embeddings

Under CortexKit, AFT defaults to Local AI Engine (Synapse) for embeddings and
reranking. Standalone AFT defaults to fastembed and leaves reranking off.
To select a specific Synapse model, set it in **user configuration**
(`~/.config/cortexkit/aft.jsonc`):

```json
{
  "semantic": {
    "backend": "synapse",
    "model": "gte-modernbert-base-f16"
  }
}
```

Use a model ID served by your Synapse installation (`models.list`), or omit
`model` to use the row marked `default_for_task: "embed"`. Run AFT under the
SubC daemon with Synapse registered. Synapse is not an in-process embedding
model. AFT uses the running daemon's connection unless you set
`subc.connection_file` in user config. Missing
connection configuration reports `synapse_missing_connection_file`; failed
daemon connections report `synapse_daemon_unavailable`; a missing management
surface reports `synapse_capability_unavailable`. These reasons explain why the
semantic index is not ready; lexical search remains usable.

The semantic index records the selected fingerprint. With no model set, AFT
sends the default model's fingerprint on each request without sending a model
name; a different default fingerprint on restart causes a rebuild. If an older
Synapse lists no default and no model is configured, meaning search reports the
missing model and uses word matching. Setup has no provider picker,
and doctor does not probe Synapse specifically: inspect live semantic-index
status in a running AFT session rather than interpreting installed binaries as
proof of Synapse connectivity. A future provider picker/doctor probe would need
to use the daemon's catalog and `models.list`, not a local model-file check.

## Reranker backend integration

The remote and Synapse backends are selected through `search.rerank`. Each
context builds its backend on a separate thread when configuration changes.
Searches read the installed backend without waiting for construction; while a
build is pending or fails, they keep the fused order and report the slot's
reason the backend is not ready. Failed builds retry with bounded backoff.

Remote accepts a base endpoint and appends `/rerank`. The default wire format
sends `model`, `query`, `documents`, and `top_n` equal to the submitted batch
size. The server must return every document index exactly once with a finite
`relevance_score` in `[0,1]`. The maximum batch defaults to 20 and can be supplied
by the caller. `api_key_env` names the environment variable containing the bearer
key. Errors do not include credentials, request bodies, or vendor response
bodies; redirects are refused so credentials cannot leak to another host.

**TEI selection rule:** use `tei+http://host` or `tei+https://host` in the existing
endpoint field. The prefix is stripped before connecting; the request is
`{query, texts}` and the response is `[{index, score}]`. No new config key is
needed. Use a base URL, not a URL already ending in `/rerank`.

Synapse uses the same SubC connection file and management-route identity as
embeddings, but requires `models.list` and `rerank.score`, not embedding ops.
The caller must supply whether AFT is running under SubC. A backend constructor
accepts an optional rerank model, an optional explicit fingerprint, and a queue
budget. Without a fingerprint override, `SynapseReranker::connect` discovers the
pin via `models.list` under the constructor's bounded deadline, off the search
path. It selects the row marked `default_for_task: "rerank"` when no model is
configured. If no such row exists, it reports that a model is required.
It returns an error rather than installing a backend if discovery fails.
`fingerprint()` never performs I/O and returns a pin fixed for the backend's
entire lifetime. Concurrent score calls wait for the transport lock up to their
own deadlines; an expired wait returns `Timeout`.
Every score request sends `required_fingerprint`, refuses equivalent substitutions,
and sends both `max_queue_ms` and `deadline_ms`. A refused substitution is
reported with the old and new pins when discovery still fits the deadline.
Synapse scores are finite raw logits, not probabilities. Batches above 20 are
refused before routing. Connect, catalog, route setup, and scoring share the
caller's total deadline, with no request retries.

The backends use the shared trait in `commands::semantic_search::rerank` and
its context-owned backend slot. Remote construction uses the configured endpoint,
model, and `api_key_env`; its transport batch maximum defaults to 20. Synapse
construction reuses resolved embedding connection settings and the actual
daemon-mode flag. It discovers the chosen model's fingerprint, which remains
fixed for that backend instance.
The discovery deadline is the configured scoring timeout capped at five seconds;
the queue budget is 100 ms, further bounded by each scoring deadline. The config
block has no separate batch, fingerprint, or queue keys.
