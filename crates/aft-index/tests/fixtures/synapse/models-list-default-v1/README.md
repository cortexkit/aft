# Synapse `models.list` default model responses

These three samples came from the Synapse `models.list` handler at Synapse
master commit `a89eee1d`. They are copied byte for byte from the contract
reference; `SHA256SUMS` records the upstream checksums.

- `both-tasks-marked.json`: Qwen3 is the embedding default; GTE is the reranking default.
- `one-pair-installed.json`: GTE supplies both defaults when Qwen3 is not installed.
- `nothing-installed.json`: the model list is empty, with no default markers.

To regenerate the reference in the Synapse repository:

```sh
SYNAPSE_REGENERATE_MODELS_LIST_DEFAULT_SAMPLES=1 cargo test --locked -p synapse-module --lib models_list_default_samples_v1_are_current
```
